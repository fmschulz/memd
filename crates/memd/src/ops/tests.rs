use super::*;
use crate::config::ProjectAliasScopeConfig;
use crate::index::SparseIndex;
use crate::store::persistent::{PersistentStore, PersistentStoreConfig};
use crate::store::{MemoryStore, Store};
use crate::types::lifecycle::MemoryTier;
use proptest::prelude::*;
use serde::de::DeserializeOwned;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// Serialize tests that mutate process-global routing flags, dirty tracker, or env vars.
static FALLBACK_FLAG_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn with_fallback_flag() -> tokio::sync::MutexGuard<'static, ()> {
    FALLBACK_FLAG_MUTEX.lock().await
}

struct ProjectAliasResetGuard;
impl Drop for ProjectAliasResetGuard {
    fn drop(&mut self) {
        set_project_aliases(Vec::new());
        set_cross_tenant_project_fallback(false);
    }
}

struct EnvGuard {
    home: Option<String>,
    default_tenant: Option<String>,
}
impl EnvGuard {
    fn capture() -> Self {
        Self {
            home: std::env::var("HOME").ok(),
            default_tenant: std::env::var("MEMD_DEFAULT_TENANT").ok(),
        }
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.home {
            Some(prev) => std::env::set_var("HOME", prev),
            None => std::env::remove_var("HOME"),
        }
        match &self.default_tenant {
            Some(prev) => std::env::set_var("MEMD_DEFAULT_TENANT", prev),
            None => std::env::remove_var("MEMD_DEFAULT_TENANT"),
        }
    }
}

fn make_store() -> MemoryStore {
    MemoryStore::new()
}

fn make_persistent_store() -> (PersistentStore, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    })
    .unwrap();
    (store, dir)
}

fn make_sparse_persistent_store() -> (PersistentStore, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        enable_dense_search: false,
        enable_hybrid_search: true,
        hybrid_config: Some(crate::store::HybridConfig {
            dense_k: 0,
            enable_sparse: true,
            enable_rerank: false,
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    (store, dir)
}

fn parse_tool_payload<T: DeserializeOwned>(result: &Value) -> T {
    let text = result["content"][0]["text"]
        .as_str()
        .expect("tool response should include JSON text");
    serde_json::from_str(text).expect("tool response text should parse as JSON payload")
}

fn p<T: DeserializeOwned>(v: Value) -> T {
    serde_json::from_value(v).unwrap()
}

fn ok_payload<T: DeserializeOwned>(res: Result<Value, McpError>) -> T {
    parse_tool_payload(&res.unwrap())
}

fn tags(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| (*s).to_string()).collect()
}

fn add_params(tenant: &str, text: &str, chunk_type: &str) -> AddParams {
    AddParams {
        tenant_id: tenant.to_string(),
        text: text.to_string(),
        chunk_type: chunk_type.to_string(),
        ..Default::default()
    }
}

fn search_params(tenant: &str, query: &str) -> SearchParams {
    SearchParams {
        tenant_id: tenant.to_string(),
        query: query.to_string(),
        k: 10,
        ..Default::default()
    }
}

async fn add_memory(store: &impl Store, params: AddParams) -> AddResult {
    ok_payload(handle_memory_add(store, None, params).await)
}

async fn search_memory(store: &impl Store, params: SearchParams) -> SearchResult {
    ok_payload(handle_memory_search(store, params).await)
}

fn rescue_scope(tenant: &TenantId, project: &str) -> Vec<ProjectSearchScope> {
    vec![ProjectSearchScope {
        tenant_id: tenant.clone(),
        project_id: Some(project.to_string()),
    }]
}

fn project_chunk(tenant: &TenantId, project: &str, text: &str, created: i64) -> MemoryChunk {
    let mut chunk = MemoryChunk::new(tenant.clone(), text, ChunkType::Summary)
        .with_project(ProjectId::new(Some(project.to_string())));
    chunk.timestamp_created = created;
    chunk
}

fn job_chunk(tenant: &TenantId, text: &str, created: i64) -> MemoryChunk {
    project_chunk(tenant, "p", text, created)
}

fn index_pending(store: &PersistentStore, tenant: &TenantId, id: &ChunkId) {
    store.sparse_index().unwrap().delete(tenant, id).unwrap();
    store.sparse_index().unwrap().commit().unwrap();
    store
        .metadata()
        .mark_index_pending(tenant, std::slice::from_ref(id), 1)
        .unwrap();
}

async fn search_ids(
    store: &PersistentStore,
    tenant: &TenantId,
    query: &str,
    k: usize,
) -> Vec<(String, f32)> {
    let payload = search_memory(
        store,
        SearchParams {
            project_id: Some("p".into()),
            k,
            ..search_params(tenant.as_str(), query)
        },
    )
    .await;
    payload
        .results
        .into_iter()
        .map(|r| (r.chunk_id, r.score))
        .collect()
}

async fn rescue_in(
    store: &impl Store,
    tenant: &TenantId,
    project: &str,
    query: &str,
) -> Vec<(MemoryChunk, f32)> {
    exact_lexical_candidates_for_project_scopes(store, &rescue_scope(tenant, project), query)
        .await
        .unwrap()
}

async fn rescued_texts(
    store: &impl Store,
    tenant: &TenantId,
    project: &str,
    query: &str,
) -> Vec<String> {
    rescue_in(store, tenant, project, query)
        .await
        .into_iter()
        .map(|(chunk, _)| chunk.text)
        .collect()
}

fn project_brief_digest_fixture(
    tenant: &TenantId,
    project_id: &str,
    summary: &str,
    source_updated_at_ms: i64,
) -> TaskArtifact {
    let (artifact_id, task_id, digest_key) =
        crate::task_memory::stable_digest_identity(tenant, DIGEST_ROLE_PROJECT_BRIEF, project_id);
    let mut artifact = TaskArtifact::new_digest(
        tenant.clone(),
        task_id,
        digest_key,
        DIGEST_ROLE_PROJECT_BRIEF,
    );
    artifact.artifact_id = artifact_id;
    artifact.project_id = ProjectId::new(Some(project_id.to_string()));
    artifact.summary = Some(summary.to_string());
    artifact.source_updated_at_ms = Some(source_updated_at_ms);
    artifact
}

struct SearchMissStore {
    chunks: Mutex<Vec<MemoryChunk>>,
    outcome_times: Mutex<Vec<i64>>,
    usage_events: Mutex<Vec<crate::store::usage::UsageEvent>>,
    project_scans: AtomicUsize,
    index_lookups: AtomicUsize,
    indexed_hits: Mutex<Option<Vec<ChunkId>>>,
    scope_hits: Mutex<HashMap<String, Vec<ChunkId>>>,
    gets: AtomicUsize,
    unindexed_calls: AtomicUsize,
    unindexed: Mutex<Option<UnindexedChunks>>,
}

impl SearchMissStore {
    fn new(chunks: Vec<MemoryChunk>) -> Self {
        Self {
            chunks: Mutex::new(chunks),
            outcome_times: Mutex::new(Vec::new()),
            usage_events: Mutex::new(Vec::new()),
            project_scans: AtomicUsize::new(0),
            index_lookups: AtomicUsize::new(0),
            indexed_hits: Mutex::new(None),
            scope_hits: Mutex::new(HashMap::new()),
            gets: AtomicUsize::new(0),
            unindexed_calls: AtomicUsize::new(0),
            unindexed: Mutex::new(None),
        }
    }
}

#[async_trait::async_trait]
impl Store for SearchMissStore {
    async fn add(&self, chunk: MemoryChunk) -> crate::error::Result<ChunkId> {
        let id = chunk.chunk_id.clone();
        self.chunks.lock().unwrap().push(chunk);
        Ok(id)
    }
    async fn add_batch(&self, chunks: Vec<MemoryChunk>) -> crate::error::Result<Vec<ChunkId>> {
        let ids = chunks.iter().map(|c| c.chunk_id.clone()).collect();
        self.chunks.lock().unwrap().extend(chunks);
        Ok(ids)
    }
    async fn get(
        &self,
        tenant_id: &TenantId,
        chunk_id: &ChunkId,
    ) -> crate::error::Result<Option<MemoryChunk>> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .chunks
            .lock()
            .unwrap()
            .iter()
            .find(|c| &c.tenant_id == tenant_id && &c.chunk_id == chunk_id)
            .cloned())
    }
    async fn list_tenants(&self) -> crate::error::Result<Vec<TenantId>> {
        let mut tenants: Vec<_> = self
            .chunks
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.tenant_id.clone())
            .collect();
        tenants.sort_by(|l, r| l.as_str().cmp(r.as_str()));
        tenants.dedup_by(|l, r| l.as_str() == r.as_str());
        Ok(tenants)
    }
    async fn list_tasks(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: usize,
    ) -> crate::error::Result<Vec<crate::task_memory::TaskRecord>> {
        Ok(Vec::new())
    }
    async fn search_task_projection_chunk_ids(
        &self,
        _: &TenantId,
        _: &crate::task_memory::TaskSearchFilters,
        _: usize,
    ) -> crate::error::Result<Vec<ChunkId>> {
        Ok(Vec::new())
    }
    async fn outcome_priors(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: &[ChunkId],
        now_ms: i64,
    ) -> crate::error::Result<Vec<crate::store::OutcomePrior>> {
        self.outcome_times.lock().unwrap().push(now_ms);
        Ok(Vec::new())
    }
    async fn record_retrieval_episode(
        &self,
        _: crate::store::RetrievalEpisode,
        _: Vec<crate::store::RetrievalEpisodeItem>,
    ) -> crate::error::Result<()> {
        Ok(())
    }
    fn record_usage_event(&self, event: crate::store::usage::UsageEvent) {
        self.usage_events.lock().unwrap().push(event);
    }
    async fn resolve_artifacts_for_chunks(
        &self,
        _: &TenantId,
        _: &[ChunkId],
    ) -> crate::error::Result<HashMap<String, TaskArtifact>> {
        Ok(HashMap::new())
    }
    async fn search(
        &self,
        _: &TenantId,
        query: &str,
        _: usize,
    ) -> crate::error::Result<Vec<MemoryChunk>> {
        Ok(if query.is_empty() {
            self.chunks.lock().unwrap().clone()
        } else {
            Vec::new()
        })
    }
    async fn search_with_scores(
        &self,
        _: &TenantId,
        _: &str,
        _: usize,
    ) -> crate::error::Result<Vec<(MemoryChunk, f32)>> {
        Ok(Vec::new())
    }
    async fn list_chunks(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> crate::error::Result<Vec<MemoryChunk>> {
        Ok(self
            .chunks
            .lock()
            .unwrap()
            .iter()
            .filter(|c| &c.tenant_id == tenant_id)
            .skip(offset)
            .take(limit)
            .cloned()
            .collect())
    }
    async fn list_chunks_for_project(
        &self,
        tenant_id: &TenantId,
        project_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> crate::error::Result<Vec<MemoryChunk>> {
        self.project_scans.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .chunks
            .lock()
            .unwrap()
            .iter()
            .filter(|c| {
                &c.tenant_id == tenant_id
                    && (project_id.is_none() || c.project_id.as_option() == project_id)
            })
            .skip(offset)
            .take(limit)
            .cloned()
            .collect())
    }
    async fn exact_term_chunk_ids(
        &self,
        _: &TenantId,
        project_id: Option<&str>,
        _: &str,
        max_matches: usize,
    ) -> crate::error::Result<crate::store::ExactTermLookup> {
        use crate::store::ExactTermLookup;
        self.index_lookups.fetch_add(1, Ordering::SeqCst);
        let hits = self
            .scope_hits
            .lock()
            .unwrap()
            .get(project_id.unwrap_or_default())
            .cloned()
            .or_else(|| self.indexed_hits.lock().unwrap().clone());
        Ok(match hits {
            None => ExactTermLookup::NoIndex,
            Some(ids) if ids.len() > max_matches => ExactTermLookup::Common,
            Some(ids) => ExactTermLookup::Rare(ids),
        })
    }
    async fn unindexed_chunks(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: usize,
    ) -> crate::error::Result<UnindexedChunks> {
        self.unindexed_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .unindexed
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| UnindexedChunks::Chunks(Vec::new())))
    }
    async fn delete(&self, _: &TenantId, _: &ChunkId) -> crate::error::Result<bool> {
        Ok(false)
    }
    async fn stats(&self, _: &TenantId) -> crate::error::Result<StoreStats> {
        Ok(StoreStats::default())
    }
}

struct CountingEmbedder {
    inner: crate::embeddings::MockEmbedder,
    calls: Arc<AtomicUsize>,
}
#[async_trait::async_trait]
impl crate::embeddings::Embedder for CountingEmbedder {
    async fn embed_texts(
        &self,
        texts: &[&str],
    ) -> crate::error::Result<Vec<crate::embeddings::EmbeddingResult>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.embed_texts(texts).await
    }
    async fn embed_query(
        &self,
        query: &str,
    ) -> crate::error::Result<crate::embeddings::EmbeddingResult> {
        self.inner.embed_query(query).await
    }
    fn dimension(&self) -> usize {
        self.inner.dimension()
    }
    fn config(&self) -> &crate::embeddings::EmbeddingConfig {
        self.inner.config()
    }
}

fn make_counting_store() -> (PersistentStore, TempDir, Arc<AtomicUsize>) {
    let (mut store, dir) = make_persistent_store();
    let calls = Arc::new(AtomicUsize::new(0));
    let embedder = Arc::new(CountingEmbedder {
        inner: crate::embeddings::MockEmbedder::new(),
        calls: Arc::clone(&calls),
    });
    store.set_dense_searcher_for_tests(Arc::new(
        crate::store::dense::DenseSearcher::with_embedder(
            embedder,
            crate::store::dense::DenseSearchConfig {
                persist: false,
                ..Default::default()
            },
        ),
    ));
    (store, dir, calls)
}

// =========================================================================
// Pure helpers & formatting
// =========================================================================

#[test]
fn observed_time_formatting_and_text_prefix_rendering() {
    assert_eq!(format_epoch_ms_date(1_683_504_000_000), "2023-05-08");
    assert_eq!(format_epoch_ms_date(0), "1970-01-01");
    assert_eq!(format_epoch_ms_date(1_583_020_800_000), "2020-03-01");
    assert_eq!(
        format_epoch_ms_date(1_683_504_000_000 + 13 * 3_600_000),
        "2023-05-08"
    );

    let tenant = TenantId::new("render_event_time").unwrap();
    let mut dated = MemoryChunk::new(tenant.clone(), "had lunch with Alex", ChunkType::Message);
    dated.timestamp_observed = Some(1_683_504_000_000);
    let plain = MemoryChunk::new(tenant, "no event time here", ChunkType::Message);
    let mut chunks = vec![(dated, 1.0_f32), (plain, 0.5_f32)];
    render_observed_time_into_text(&mut chunks);

    assert_eq!(chunks[0].0.text, "[2023-05-08] had lunch with Alex");
    assert_eq!(chunks[1].0.text, "no event time here");
}

#[test]
fn search_ranking_and_query_helpers() {
    let query = "this is a very long and complex search query with many tokens";
    assert_eq!(adaptive_fetch_k(10, query, false), 20);
    assert_eq!(adaptive_fetch_k(10, query, true), 100);
    assert_eq!(adaptive_fetch_k(10, "short query", false), 10);

    assert_eq!(
        normalize_query_for_repair("Alpha!unique?marker").as_deref(),
        Some("alpha unique marker")
    );
    assert!(normalize_query_for_repair("clean query").is_none());

    let tenant = TenantId::new("memd").unwrap();
    let preferred = MemoryChunk::new(
        tenant.clone(),
        "older preferred project summary",
        ChunkType::Summary,
    );
    let raw = MemoryChunk::new(
        tenant.clone(),
        "strong raw lexical match",
        ChunkType::Summary,
    );
    let merged = merge_preferred_and_raw(vec![(preferred, 1.0)], vec![(raw.clone(), 20.0)], 2);
    assert_eq!(merged[0].0.chunk_id, raw.chunk_id);
    assert_eq!(merged[0].1, 20.0);

    let mk = |uri: Option<&str>, text: &str| {
        let mut c = MemoryChunk::new(tenant.clone(), text, ChunkType::Doc);
        c.source.uri = uri.map(str::to_string);
        c
    };
    let out = dedupe_scored_chunks_by_source_uri(vec![
        (mk(Some("doc:a"), "a1"), 0.9),
        (mk(Some("doc:a"), "a2"), 0.8),
        (mk(None, "no uri 1"), 0.7),
        (mk(Some("doc:b"), "b1"), 0.6),
        (mk(None, "no uri 2"), 0.5),
    ]);
    assert_eq!(
        out.iter().map(|(_, s)| *s).collect::<Vec<_>>(),
        [0.9, 0.7, 0.6, 0.5]
    );
    assert_eq!(out[0].0.source.uri.as_deref(), Some("doc:a"));
    assert_eq!(out[2].0.source.uri.as_deref(), Some("doc:b"));
}

#[tokio::test]
async fn writer_identity_stays_anonymous_without_explicit_agent_id() {
    assert_eq!(
        resolved_agent_id(Some("codex@0.12")),
        Some("codex@0.12".to_string())
    );
    assert!(resolved_agent_id(Some("   ")).is_none());
    assert!(resolved_agent_id(Some("")).is_none());
    assert!(resolved_agent_id(None).is_none());

    let store = make_store();
    let tenant = TenantId::new("writer_anon").unwrap();

    let anon: TaskArtifactResult = ok_payload(
        handle_task_start(
            &store,
            None,
            p(json!({
                "tenant_id": "writer_anon", "project_id": "proj", "goal": "anon"
            })),
        )
        .await,
    );
    assert!(store
        .get_task_artifact(&tenant, &anon.artifact_id)
        .await
        .unwrap()
        .unwrap()
        .agent_id
        .is_none());

    let explicit: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "writer_anon", "project_id": "proj", "agent_id": "planner-override", "goal": "explicit"
    }))).await);
    assert_eq!(
        store
            .get_task_artifact(&tenant, &explicit.artifact_id)
            .await
            .unwrap()
            .unwrap()
            .agent_id
            .as_deref(),
        Some("planner-override")
    );
}

// =========================================================================
// Ops regressions & store capability defaults
// =========================================================================

#[tokio::test]
async fn ops_regression_verify_rejects_unrelated_recent_artifact() {
    let store = make_store();
    let tenant = TenantId::new("verify_ops").unwrap();
    let mut artifact = TaskArtifact::new(ArtifactKind::Evidence, tenant, "task");
    artifact.summary = Some("Orchids bloom during spring".into());
    artifact.supports_claim = Some(true);
    artifact.validation = tags(&["Orchid growth was measured"]);
    let id = artifact.artifact_id.clone();
    store
        .add_task_artifact(artifact.clone(), build_task_projections(&artifact))
        .await
        .unwrap();

    let payload: ArtifactVerifyResult = ok_payload(
        handle_artifact_verify(
            &store,
            p(json!({
                "tenant_id": "verify_ops", "claim": "databases preserve atomic transactions",
                "candidate_artifact_ids": [id]
            })),
        )
        .await,
    );
    assert_eq!(
        payload.grounding_status,
        GroundingStatus::InsufficientGrounding
    );
    assert!(payload.supporting_artifacts.is_empty());
}

#[tokio::test]
async fn ops_regression_resume_finds_task_beyond_recent_500() {
    let _guard = with_fallback_flag().await;
    let store = make_store();
    let tenant = TenantId::new("resume_ops").unwrap();
    for i in 0..501 {
        let mut artifact =
            TaskArtifact::new(ArtifactKind::TaskStart, tenant.clone(), format!("task-{i}"));
        artifact.timestamp_created = i + 1;
        artifact.goal = Some("Resume old tasks".into());
        store
            .add_task_artifact(artifact.clone(), build_task_projections(&artifact))
            .await
            .unwrap();
    }
    assert!(!store
        .list_tasks(&tenant, None, 500)
        .await
        .unwrap()
        .iter()
        .any(|t| t.task_id == "task-0"));
    let (_, resume) = ensure_task_resume_digest(&store, &tenant, "task-0")
        .await
        .unwrap();
    assert_eq!(resume.task.task_id, "task-0");

    let aliases = [TenantId::new("empty_alias").unwrap(), tenant.clone()];
    let candidates = candidate_chunk_ids_for_tenants_and_mode(
        &store,
        &aliases,
        QueryMode::ResumeTask,
        &TaskSearchFilters {
            task_id: Some("task-0".into()),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap();
    assert!(
        !candidates.is_empty(),
        "an empty alias must not hide the task in its owning tenant"
    );
    assert!(
        ensure_task_resume_digest(&store, &TenantId::new("foreign").unwrap(), "task-0")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn ops_regression_hot_context_hides_superseded_and_expired() {
    let (store, _dir) = make_persistent_store();
    let tenant = TenantId::new("hot_ops").unwrap();
    for (text, delta) in [
        (
            "old runbook",
            LifecycleDelta {
                status: Some(ChunkStatus::Superseded),
                ..Default::default()
            },
        ),
        (
            "expired runbook",
            LifecycleDelta {
                expires_at_ms: Some(Some(1)),
                ..Default::default()
            },
        ),
        ("live runbook", LifecycleDelta::default()),
    ] {
        store
            .add_chunk_with_lifecycle(
                MemoryChunk::new(tenant.clone(), text, ChunkType::Doc)
                    .with_tags(tags(&["ctx:tier:hot"])),
                delta,
            )
            .await
            .unwrap();
    }
    let payload: ContextFindRelevantContextResult = ok_payload(
        handle_context_find_relevant_context(
            &store,
            p(json!({"tenant_id": "hot_ops", "task": "unmatched", "include_hot": true, "k": 5})),
        )
        .await,
    );
    assert_eq!(payload.results.len(), 1);
    assert_eq!(payload.results[0].text, "live runbook");
}

#[tokio::test]
async fn ops_regression_failed_add_does_not_count_usage() {
    let store = SearchMissStore::new(vec![]);
    let res = handle_memory_add(
        &store,
        None,
        AddParams {
            expires_at_ms: Some(123),
            ..add_params("usage_ops", "Durable test note", "doc")
        },
    )
    .await;
    assert!(
        res.is_err(),
        "nonpersistent stores cannot apply explicit lifecycle fields"
    );
    assert!(store.usage_events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ops_regression_reused_add_does_not_count_usage() {
    let (store, _dir) = make_persistent_store();
    for _ in 0..2 {
        add_memory(
            &store,
            add_params("usage_ops", "An exact durable memory", "doc"),
        )
        .await;
    }
    let events = store
        .metadata()
        .usage_events_since(0, Some("usage_ops"), None)
        .unwrap();
    assert_eq!(events.iter().filter(|e| e.op == "add").count(), 1);
    assert_eq!(events.iter().filter_map(|e| e.chunk_count).sum::<i64>(), 1);
}

#[tokio::test]
async fn store_defaults_report_unsupported_capabilities() {
    let store = SearchMissStore::new(Vec::new());
    let err = store
        .get_task_artifact(&TenantId::new("unsupported").unwrap(), "artifact")
        .await
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("store capability unsupported: task artifact lookup"));
}

// =========================================================================
// Validation, property tests, and fixed ranking clock
// =========================================================================

#[tokio::test]
async fn search_empty_store_and_parameter_validation() {
    let store = make_store();
    let empty = handle_memory_search(&store, search_params("test", "hello"))
        .await
        .unwrap();
    assert!(empty["content"].is_array());
    assert!(parse_tool_payload::<SearchResult>(&empty)
        .results
        .is_empty());

    for (label, params, substr) in [
        (
            "k=0",
            SearchParams {
                k: 0,
                ..search_params("test", "hello")
            },
            None,
        ),
        (
            "k=101",
            SearchParams {
                k: 101,
                ..search_params("test", "hello")
            },
            None,
        ),
        (
            "neg ranking_time",
            SearchParams {
                ranking_time_ms: Some(-1),
                ..search_params("test", "hello")
            },
            Some("ranking_time_ms"),
        ),
    ] {
        let McpError::InvalidParams(msg) =
            handle_memory_search(&store, params).await.expect_err(label)
        else {
            panic!("{label}: expected InvalidParams");
        };
        if let Some(s) = substr {
            assert!(msg.contains(s), "{label}: got {msg}");
        }
    }
}

#[tokio::test]
async fn invalid_input_params_rejected() {
    let store = make_store();
    assert!(matches!(
        handle_memory_search(&store, search_params("invalid-tenant", "test")).await,
        Err(McpError::InvalidParams(_))
    ));
    assert!(matches!(
        handle_memory_add(&store, None, add_params("test", "hello", "invalid_type")).await,
        Err(McpError::InvalidParams(_))
    ));
    assert!(matches!(
        handle_memory_get(
            &store,
            p(json!({"tenant_id": "test", "chunk_id": "not-a-uuid"}))
        )
        .await,
        Err(McpError::InvalidParams(_))
    ));
}

#[tokio::test]
async fn fixed_ranking_time_suppresses_attribution_usage_and_pins_outcome_clock() {
    let ranking_time_ms = 1_700_000_000_000_i64;
    let store = make_store();
    let tenant = TenantId::new("fixed_search_read_only").unwrap();
    store
        .add(MemoryChunk::new(
            tenant.clone(),
            "car workshop evidence",
            ChunkType::Doc,
        ))
        .await
        .unwrap();

    let response = handle_memory_search(
        &store,
        SearchParams {
            ranking_time_ms: Some(ranking_time_ms),
            ..search_params(tenant.as_str(), "car workshop")
        },
    )
    .await
    .unwrap();
    let result: SearchResult = parse_tool_payload(&response);
    assert_eq!(result.results.len(), 1);
    assert!(result.retrieval_episode_id.is_none());
    assert!(result.ranking_policy.is_none());
    assert_eq!(
        parse_tool_payload::<Value>(&response).get("retrieval_episode_id"),
        Some(&Value::Null)
    );

    let chunk = MemoryChunk::new(tenant.clone(), "evidence", ChunkType::Doc);
    let spy = SearchMissStore::new(vec![chunk.clone()]);
    let mut params = SearchParams {
        ranking_time_ms: Some(ranking_time_ms),
        ..search_params(tenant.as_str(), "car workshop")
    };
    record_search_usage_event(&spy, &tenant, &params, 1);
    assert!(spy.usage_events.lock().unwrap().is_empty());

    params.ranking_time_ms = None;
    record_search_usage_event(&spy, &tenant, &params, 1);
    assert_eq!(spy.usage_events.lock().unwrap().len(), 1);

    outcome_rank_candidate_pool(
        &spy,
        &tenant,
        None,
        vec![(chunk, 1.0)],
        RankingPolicyMode::Shadow,
        Some(ranking_time_ms),
    )
    .await
    .unwrap();
    assert_eq!(
        spy.outcome_times.lock().unwrap().as_slice(),
        &[ranking_time_ms]
    );
}

proptest! {
    #[test]
    fn validate_search_k_property(k in 0usize..=200usize) {
        let result = validate_search_k(k);
        if (1..=100).contains(&k) { prop_assert!(result.is_ok()); }
        else { prop_assert!(matches!(result, Err(McpError::InvalidParams(_)))); }
    }

    #[test]
    fn validate_search_time_range_order_property(day_a in 1u8..=28, day_b in 1u8..=28) {
        let filters = SearchFilters {
            time_range: Some(TimeRange {
                from: Some(format!("2026-01-{day_a:02}T00:00:00Z")),
                to: Some(format!("2026-01-{day_b:02}T23:59:59Z")),
            }),
            ..Default::default()
        };
        let result = validate_search_time_range(Some(&filters));
        if day_a <= day_b { prop_assert!(result.is_ok()); }
        else { prop_assert!(matches!(result, Err(McpError::InvalidParams(_)))); }
    }

    #[test]
    fn validate_search_time_range_rejects_invalid_iso(invalid in "[A-Za-z]{1,16}") {
        let filters = SearchFilters {
            time_range: Some(TimeRange {
                from: Some(invalid),
                to: Some("2026-01-01T00:00:00Z".into()),
            }),
            ..Default::default()
        };
        prop_assert!(matches!(validate_search_time_range(Some(&filters)), Err(McpError::InvalidParams(_))));
    }
}

// =========================================================================
// Core CRUD, splitting, filtering, citations, repair, compact & health
// =========================================================================

#[tokio::test]
async fn memory_add_get_search_and_delete_roundtrip() {
    let store = make_store();

    let added = add_memory(&store, add_params("test", "hello world", "doc")).await;
    assert!(!added.chunk_id.is_empty());
    assert_eq!(
        added.stored_chunk_ids.as_deref(),
        Some(std::slice::from_ref(&added.chunk_id))
    );
    assert_eq!(added.admission_decision.as_deref(), Some("durable"));
    assert_eq!(added.admission_reason.as_deref(), Some("accepted"));

    let found = search_memory(&store, search_params("test", "hello")).await;
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].text, "hello world");

    let rich = add_memory(
        &store,
        AddParams {
            project_id: Some("my_project".into()),
            source: Some(SourceParams {
                path: Some("src/main.rs".into()),
                repo: Some("my-repo".into()),
                ..Default::default()
            }),
            tags: tags(&["rust", "function"]),
            ..add_params("test", "function hello() {}", "code")
        },
    )
    .await;
    let body: Value = ok_payload(
        handle_memory_get(
            &store,
            p(json!({"tenant_id": "test", "chunk_id": rich.chunk_id})),
        )
        .await,
    );
    assert_eq!(body["found"].as_bool(), Some(true));
    let chunk: MemoryChunk = serde_json::from_value(body["chunk"].clone()).unwrap();
    assert_eq!(chunk.text, "function hello() {}");
    assert_eq!(chunk.chunk_type, ChunkType::Code);
    assert_eq!(chunk.source.path.as_deref(), Some("src/main.rs"));
    assert_eq!(chunk.tags, ["rust", "function"]);

    let del: DeleteResult = ok_payload(
        handle_memory_delete(
            &store,
            p(json!({"tenant_id": "test", "chunk_id": added.chunk_id})),
        )
        .await,
    );
    assert!(del.deleted);
    let after: Value = ok_payload(
        handle_memory_get(
            &store,
            p(json!({"tenant_id": "test", "chunk_id": added.chunk_id})),
        )
        .await,
    );
    assert_eq!(after["found"].as_bool(), Some(false));
}

#[tokio::test]
async fn memory_add_batch_feedback_and_stats() {
    let store = make_store();
    let batch: AddBatchResult = ok_payload(
        handle_memory_add_batch(
            &store,
            None,
            AddBatchParams {
                tenant_id: "test".into(),
                supersede_near_duplicates: None,
                chunks: vec![
                    BatchChunkParams {
                        text: "chunk 1".into(),
                        chunk_type: "doc".into(),
                        ..Default::default()
                    },
                    BatchChunkParams {
                        text: "chunk 2".into(),
                        chunk_type: "code".into(),
                        ..Default::default()
                    },
                ],
            },
        )
        .await,
    );
    assert_eq!(batch.chunk_ids.len(), 2);

    let fb: FeedbackResult = ok_payload(handle_memory_feedback(&store, p(json!({
        "tenant_id": "test", "query": "chunk 1", "chunk_id": batch.chunk_ids[0], "relevance": "relevant"
    }))).await);
    assert!(fb.stored);

    for i in 0..2 {
        add_memory(&store, add_params("test", &format!("doc {i}"), "doc")).await;
    }
    let stats: StatsResult =
        ok_payload(handle_memory_stats(&store, None, p(json!({"tenant_id": "test"}))).await);
    assert_eq!(stats.total_chunks, 4);
    assert_eq!(stats.deleted_chunks, 0);
    assert_eq!(stats.chunk_types.get("doc"), Some(&3));
    assert_eq!(stats.chunk_types.get("code"), Some(&1));
}

#[tokio::test]
async fn split_chunk_ids_returned_across_add_dedup_and_explicit_supersede() {
    let (store, _dir) = make_persistent_store();
    let expires_at_ms = current_time_ms() + 3_600_000;

    // 1. memory.add returns every split child ID in storage order and stamps overlays.
    let split_tenant = TenantId::new("split_ids").unwrap();
    let add_resp = add_memory(
        &store,
        AddParams {
            project_id: Some("identity-contract".into()),
            expires_at_ms: Some(expires_at_ms),
            ..add_params(
                split_tenant.as_str(),
                &"This sentence is long enough to exercise deterministic document splitting. "
                    .repeat(80),
                "doc",
            )
        },
    )
    .await;
    let stored_ids = add_resp.stored_chunk_ids.expect("complete stored ids");
    assert!(stored_ids.len() > 1);
    assert_eq!(add_resp.chunk_id, stored_ids[0]);
    let listed_ids: HashSet<_> = store
        .list_chunks(&split_tenant, 1_000, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.chunk_id.to_string())
        .collect();
    assert_eq!(listed_ids.len(), stored_ids.len());
    for id in &stored_ids {
        assert!(listed_ids.contains(id));
        let resolved = store
            .get_with_lifecycle(&split_tenant, &ChunkId::parse(id).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.lifecycle.expires_at_ms, Some(expires_at_ms));
    }

    // 2. Fuzzy dedup supersession returns every split child ID and updates overlays.
    let dedup_tenant = TenantId::new("split_supersede").unwrap();
    add_memory(
        &store,
        AddParams {
            project_id: Some("identity-contract".into()),
            ..add_params(
                dedup_tenant.as_str(),
                "Original release note for the identity contract.",
                "doc",
            )
        },
    )
    .await;
    let dedup_resp: Value = ok_payload(
        handle_memory_add(
            &store,
            None,
            AddParams {
                project_id: Some("identity-contract".into()),
                expires_at_ms: Some(expires_at_ms),
                supersede_near_duplicates: Some(DedupSpec::Config(DedupConfig {
                    mode: Some("fuzzy".into()),
                    threshold: Some(1e-6),
                    scope: Some("project".into()),
                })),
                ..add_params(
                    dedup_tenant.as_str(),
                    &"Replacement release note with enough detail for deterministic splitting. "
                        .repeat(80),
                    "doc",
                )
            },
        )
        .await,
    );
    let dedup_ids = dedup_resp["stored_chunk_ids"].as_array().unwrap();
    assert!(dedup_ids.len() > 1);
    assert_eq!(dedup_ids[0].as_str(), dedup_resp["chunk_id"].as_str());
    assert_eq!(dedup_resp["superseded_ids"].as_array().unwrap().len(), 1);
    for id in dedup_ids {
        let resolved = store
            .get_with_lifecycle(
                &dedup_tenant,
                &ChunkId::parse(id.as_str().unwrap()).unwrap(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.lifecycle.expires_at_ms, Some(expires_at_ms));
    }

    // 3. Explicit memory.supersede returns every replacement split child ID.
    let exp_tenant = TenantId::new("explicit_split_supersede").unwrap();
    let old_id = store
        .add(MemoryChunk::new(
            exp_tenant.clone(),
            "Original release note.",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    let sup_resp: Value = ok_payload(
        handle_memory_supersede(
            &store,
            None,
            SupersedeParams {
                tenant_id: exp_tenant.to_string(),
                old_chunk_id: old_id.to_string(),
                new_text: "A deterministic replacement sentence for split identity. ".repeat(80),
                chunk_type: "doc".into(),
                project_id: None,
                source: None,
                tags: vec![],
            },
        )
        .await,
    );
    let sup_ids = sup_resp["new_stored_chunk_ids"].as_array().unwrap();
    assert!(sup_ids.len() > 1);
    assert_eq!(sup_resp["new_chunk_id"], sup_ids[0]);
}

#[tokio::test]
async fn search_filters_by_project_type_time_range_and_episode() {
    let store = make_store();

    for (proj, text) in [
        ("project_a", "project a chunk"),
        ("project_b", "project b chunk"),
    ] {
        add_memory(
            &store,
            AddParams {
                project_id: Some(proj.into()),
                ..add_params("t_proj", text, "doc")
            },
        )
        .await;
    }
    let proj_res = search_memory(
        &store,
        SearchParams {
            project_id: Some("project_a".into()),
            ..search_params("t_proj", "chunk")
        },
    )
    .await;
    assert_eq!(proj_res.results.len(), 1);
    assert_eq!(proj_res.results[0].text, "project a chunk");

    for (text, kind) in [
        ("doc chunk", "doc"),
        ("code chunk", "code"),
        ("trace chunk", "trace"),
    ] {
        add_memory(&store, add_params("t_type", text, kind)).await;
    }
    let type_res = search_memory(
        &store,
        SearchParams {
            filters: Some(SearchFilters {
                types: Some(tags(&["code", "doc"])),
                ..Default::default()
            }),
            ..search_params("t_type", "chunk")
        },
    )
    .await;
    assert_eq!(type_res.results.len(), 2);
    assert!(type_res
        .results
        .iter()
        .all(|r| matches!(r.chunk_type.as_str(), "doc" | "code")));

    let time_tenant = TenantId::new("t_time").unwrap();
    for (text, iso) in [
        ("old chunk", "2026-01-01T00:00:00Z"),
        ("middle chunk", "2026-01-15T12:00:00Z"),
        ("new chunk", "2026-02-01T00:00:00Z"),
    ] {
        let mut c = MemoryChunk::new(time_tenant.clone(), text, ChunkType::Doc);
        c.timestamp_created = crate::omf::time::parse_iso_datetime(iso).unwrap();
        store.add(c).await.unwrap();
    }
    let time_res = search_memory(
        &store,
        SearchParams {
            filters: Some(SearchFilters {
                time_range: Some(TimeRange {
                    from: Some("2026-01-10T00:00:00Z".into()),
                    to: Some("2026-01-20T23:59:59Z".into()),
                }),
                ..Default::default()
            }),
            ..search_params("t_time", "chunk")
        },
    )
    .await;
    assert_eq!(time_res.results.len(), 1);
    assert_eq!(time_res.results[0].text, "middle chunk");

    for (ep, text) in [("ep1", "episode alpha"), ("ep2", "episode beta")] {
        add_memory(
            &store,
            AddParams {
                episode_id: Some(ep.into()),
                ..add_params("t_ep", text, "doc")
            },
        )
        .await;
    }
    let ep_res = search_memory(
        &store,
        SearchParams {
            filters: Some(SearchFilters {
                episode_id: Some("ep1".into()),
                ..Default::default()
            }),
            ..search_params("t_ep", "episode")
        },
    )
    .await;
    assert_eq!(ep_res.results.len(), 1);
    assert_eq!(ep_res.results[0].episode_id.as_deref(), Some("ep1"));
}

#[tokio::test]
async fn search_returns_citation_with_provenance_and_offsets() {
    let store = make_store();
    let long_text = format!(
        "alpha_unique_marker {}",
        "lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(80)
    );
    let added = add_memory(
        &store,
        AddParams {
            source: Some(SourceParams {
                uri: Some("file:///tmp/test_doc.md".into()),
                repo: Some("acme/repo".into()),
                commit: Some("abc123".into()),
                path: Some("docs/test_doc.md".into()),
                tool_name: Some("ingest".into()),
                tool_call_id: Some("call-1".into()),
            }),
            ..add_params("test", &long_text, "doc")
        },
    )
    .await;
    assert!(added.stored_chunk_ids.unwrap().len() > 1);

    let res = search_memory(&store, search_params("test", "alpha_unique_marker")).await;
    let citation = res.results[0]
        .citation
        .as_ref()
        .expect("citation should be present");
    assert!(!citation.citation_id.is_empty() && !citation.content_hash.is_empty());
    assert_eq!(citation.source_path.as_deref(), Some("docs/test_doc.md"));
    assert_eq!(citation.source_tool_name.as_deref(), Some("ingest"));
    assert!(citation.chunk_index.is_some() && citation.total_chunks.is_some());
    assert!(citation.char_start.is_some() && citation.char_end.is_some());
}

#[tokio::test]
async fn search_repair_loop_recovers_result() {
    let store = make_store();
    add_memory(&store, add_params("test", "alpha unique marker", "doc")).await;

    let res = search_memory(
        &store,
        SearchParams {
            k: 5,
            ..search_params("test", "alpha!unique?marker")
        },
    )
    .await;
    assert_eq!(res.results.len(), 1);
    assert_eq!(res.results[0].text, "alpha unique marker");
    let info = res
        .repair_info
        .as_ref()
        .expect("repair_info should be present");
    assert!(info.attempted && info.repaired);
    assert_eq!(info.repaired_query.as_deref(), Some("alpha unique marker"));
}

#[tokio::test]
async fn memory_search_compact_omits_large_fields_but_keeps_trust_metadata() {
    let store = make_store();
    for i in 0..5 {
        add_memory(
            &store,
            add_params(
                "test",
                &format!(
                    "alpha compact response fixture {i} {}",
                    "long repeated context ".repeat(80)
                ),
                "doc",
            ),
        )
        .await;
    }

    let payload = search_memory(
        &store,
        SearchParams {
            k: 5,
            compact: true,
            token_budget: Some(1200),
            include_text: Some(false),
            include_artifact: Some(false),
            ..search_params("test", "alpha compact response")
        },
    )
    .await;
    assert!(!payload.results.is_empty());
    let budget = payload
        .budget_info
        .expect("compact search should include budget info");
    assert_eq!(budget.requested_budget, Some(1200));
    assert!(
        budget.omitted_fields.contains(&"text".to_string())
            && budget.omitted_fields.contains(&"artifact".to_string())
    );
    for hit in payload.results {
        assert!(!hit.chunk_id.is_empty() && hit.text.is_empty() && hit.artifact.is_none());
        assert_eq!(hit.trust_tier, TrustTier::SemanticCandidate);
        assert!(hit.verification_hint.requires_verification);
    }
}

#[tokio::test]
async fn memory_health_reports_empty_and_duplicate_scopes() {
    let (store, _dir) = make_persistent_store();
    let empty: MemoryHealthResult =
        ok_payload(handle_memory_health(&store, p(json!({"tenant_id": "tenant_empty"}))).await);
    assert_eq!(empty.counts.total_chunks, 0);
    assert!(empty
        .warnings
        .contains(&"no chunks found for requested scope".to_string()));

    let tenant = TenantId::new("tenant_health").unwrap();
    for text in [
        "duplicate health text",
        "duplicate health text",
        "unique health text",
    ] {
        store
            .add(MemoryChunk::new(tenant.clone(), text, ChunkType::Doc))
            .await
            .unwrap();
    }
    let payload: MemoryHealthResult = ok_payload(
        handle_memory_health(
            &store,
            p(json!({
                "tenant_id": "tenant_health", "include_examples": true, "duplicate_limit": 5
            })),
        )
        .await,
    );
    assert_eq!(payload.counts.total_chunks, 3);
    assert_eq!(payload.duplicates.unique_text_count, 2);
    assert_eq!(payload.duplicates.exact_duplicate_group_count, 1);
    assert_eq!(payload.duplicates.duplicate_row_count, 1);
    assert!((payload.duplicates.duplicate_row_ratio - (1.0 / 3.0)).abs() < 0.001);
    assert_eq!(payload.duplicates.examples.len(), 1);
    assert_eq!(payload.index_coverage.indexed_percentage, 100.0);
}

#[tokio::test]
async fn tenant_isolation() {
    let store = make_store();
    add_memory(&store, add_params("tenant_a", "secret data", "doc")).await;
    assert!(search_memory(&store, search_params("tenant_b", "secret"))
        .await
        .results
        .is_empty());
}

#[tokio::test]
async fn memory_store_lists_one_project_in_pages() {
    let store = make_store();
    let tenant = TenantId::new("memory_project_pages").unwrap();
    for i in 0..3 {
        store
            .add(project_chunk(&tenant, "p", &format!("Mine {i}."), i))
            .await
            .unwrap();
        store
            .add(project_chunk(&tenant, "q", &format!("Theirs {i}."), i))
            .await
            .unwrap();
    }
    let first = store
        .list_chunks_for_project(&tenant, Some("p"), 2, 0)
        .await
        .unwrap();
    let second = store
        .list_chunks_for_project(&tenant, Some("p"), 2, 2)
        .await
        .unwrap();
    let texts: Vec<_> = first
        .iter()
        .chain(&second)
        .map(|c| c.text.as_str())
        .collect();
    assert_eq!(texts, ["Mine 2.", "Mine 1.", "Mine 0."]);
}

// =========================================================================
// Write admission & retention TTLs (single + batch)
// =========================================================================

#[tokio::test]
async fn memory_add_admission_rejects_low_signal_and_enforces_priority_action_gate() {
    let store = make_store();

    let err = handle_memory_add(
        &store,
        None,
        AddParams {
            tags: tags(&["kind:progress"]),
            ..add_params("quality_gate", "starting to inspect the files", "summary")
        },
    )
    .await
    .expect_err("low-signal progress should be rejected");
    assert!(err
        .message()
        .contains("low-signal progress chatter needs a concrete result"));

    let err = handle_memory_add(&store, None, AddParams {
        tags: tags(&["task:status:generated", "task:role:highlight_library"]),
        ..add_params("quality_gate", "Task digest status generated. Summary: Highlight library for p contains 0 ranked lessons.", "summary")
    }).await.expect_err("generated digest wrapper should be rejected");
    assert!(err.message().contains("generated digest wrapper records"));
    assert!(search_memory(
        &store,
        search_params("quality_gate", "starting generated Highlight library")
    )
    .await
    .results
    .is_empty());

    // High-priority without Agent action is downgraded to priority:7 with warning.
    let downgraded = add_memory(
        &store,
        AddParams {
            tags: tags(&["kind:progress", "priority:9"]),
            ..add_params("quality_gate_override", "starting", "summary")
        },
    )
    .await;
    assert_eq!(downgraded.admission_decision.as_deref(), Some("durable"));
    assert!(downgraded
        .admission_warning
        .expect("downgrade warning")
        .contains("Agent action"));
    let stored = store
        .get(
            &TenantId::new("quality_gate_override").unwrap(),
            &ChunkId::parse(&downgraded.chunk_id).unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(
        stored.tags.iter().any(|t| t == "priority:7")
            && !stored.tags.iter().any(|t| t == "priority:9")
    );

    // High-priority with actionable Agent action stays durable without warning.
    let allowed = add_memory(&store, AddParams {
        tags: tags(&["kind:progress", "priority:9"]),
        ..add_params(
            "quality_gate_override_action",
            "Validation: startup memory passed after action guidance. Agent action: Verify the action guidance gate before promoting high-priority memory.",
            "summary",
        )
    }).await;
    assert!(!allowed.chunk_id.is_empty());
    assert_eq!(allowed.admission_decision.as_deref(), Some("durable"));
    assert!(allowed.admission_warning.is_none());
}

#[tokio::test]
async fn memory_add_downgrades_low_signal_conversation_progress_to_ephemeral() {
    let (store, _dir) = make_persistent_store();
    let tenant = TenantId::new("quality_gate_ephemeral").unwrap();

    let resp = add_memory(
        &store,
        AddParams {
            tags: tags(&["kind:progress"]),
            mode: Some("conversation".into()),
            ..add_params(tenant.as_str(), "starting to inspect the files", "summary")
        },
    )
    .await;
    assert_eq!(resp.admission_decision.as_deref(), Some("ephemeral"));
    assert!(resp
        .admission_reason
        .as_deref()
        .unwrap_or_default()
        .contains("short-lived hidden context"));
    assert_eq!(resp.lifecycle_tier.as_deref(), Some("history"));
    assert!(resp.expires_at_ms.is_some() && resp.review_after_ms.is_some());

    let resolved = store
        .get_with_lifecycle(&tenant, &ChunkId::parse(&resp.chunk_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.lifecycle.tier, MemoryTier::History);
    assert!(resolved
        .chunk
        .tags
        .iter()
        .any(|t| t == "admission:ephemeral"));

    assert!(search_memory(
        &store,
        search_params(tenant.as_str(), "starting to inspect the files")
    )
    .await
    .results
    .is_empty());
    let history = search_memory(
        &store,
        SearchParams {
            include_history: Some(true),
            ..search_params(tenant.as_str(), "starting to inspect the files")
        },
    )
    .await;
    assert_eq!(history.results.len(), 1);
}

#[tokio::test]
async fn memory_add_applies_retention_ttls_and_preserves_durable_exemptions() {
    let (store, _dir) = make_persistent_store();
    type RetentionCase<'a> = (&'a str, &'a str, &'a str, &'a [&'a str], Option<i64>);
    let cases: &[RetentionCase<'_>] = &[
        ("run_trace_ttl", "Command: cargo test -p memd trace_retention -- --nocapture.", "trace", &["kind:run"], Some(WRITE_ADMISSION_RUN_TRACE_TTL_MS)),
        ("run_trace_evidence", "Command: cargo test -p memd passed and supports the release gate.", "trace", &["kind:run", "kind:evidence"], None),
        ("progress_summary_ttl", "Mapped auth middleware touchpoints; next step is validating RS256 issuance.", "summary", &["kind:progress"], Some(WRITE_ADMISSION_PROGRESS_TTL_MS)),
        ("progress_summary_priority", "Decision: keep RS256 validation result for future auth work. Agent action: Reuse the validated RS256 result when debugging future auth validation work.", "summary", &["kind:progress", "priority:8"], None),
    ];

    for &(tenant_name, text, chunk_type, case_tags, expected_ttl) in cases {
        let tenant = TenantId::new(tenant_name).unwrap();
        let before_ms = current_time_ms();
        let resp = add_memory(
            &store,
            AddParams {
                tags: tags(case_tags),
                ..add_params(tenant_name, text, chunk_type)
            },
        )
        .await;
        let resolved = store
            .get_with_lifecycle(&tenant, &ChunkId::parse(&resp.chunk_id).unwrap())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(resp.admission_decision.as_deref(), Some("durable"));
        assert_eq!(resp.lifecycle_tier, None);
        assert_eq!(resolved.lifecycle.tier, MemoryTier::LongTerm);
        match expected_ttl {
            Some(ttl_ms) => {
                let exp = resp.expires_at_ms.expect(tenant_name);
                assert_eq!(resp.review_after_ms, Some(exp), "{tenant_name}");
                assert!(
                    exp >= before_ms + ttl_ms && exp <= current_time_ms() + ttl_ms,
                    "{tenant_name}"
                );
                assert_eq!(resolved.lifecycle.expires_at_ms, Some(exp));
                assert_eq!(resolved.lifecycle.review_after_ms, Some(exp));
            }
            None => {
                assert_eq!(resp.expires_at_ms, None, "{tenant_name}");
                assert_eq!(resp.review_after_ms, None, "{tenant_name}");
                assert_eq!(resolved.lifecycle.expires_at_ms, None, "{tenant_name}");
                assert_eq!(resolved.lifecycle.review_after_ms, None, "{tenant_name}");
            }
        }
    }
}

#[tokio::test]
async fn memory_add_batch_applies_admission_and_retention_per_chunk() {
    let (store, _dir) = make_persistent_store();

    let adm_tenant = TenantId::new("quality_gate_batch").unwrap();
    let adm: AddBatchResult = ok_payload(
        handle_memory_add_batch(
            &store,
            None,
            AddBatchParams {
                tenant_id: adm_tenant.to_string(),
                supersede_near_duplicates: None,
                chunks: vec![
                    BatchChunkParams {
                        text: "Validation: cargo test -p memd passed.".into(),
                        chunk_type: "summary".into(),
                        tags: tags(&["kind:progress"]),
                        ..Default::default()
                    },
                    BatchChunkParams {
                        text: "starting to inspect the files".into(),
                        chunk_type: "summary".into(),
                        tags: tags(&["kind:progress"]),
                        mode: Some("conversation".into()),
                        ..Default::default()
                    },
                ],
            },
        )
        .await,
    );
    assert_eq!(adm.chunk_ids.len(), 2);
    assert_eq!(adm.admission_decisions.unwrap(), ["durable", "ephemeral"]);
    assert_eq!(
        store
            .get_with_lifecycle(&adm_tenant, &ChunkId::parse(&adm.chunk_ids[1]).unwrap())
            .await
            .unwrap()
            .unwrap()
            .lifecycle
            .tier,
        MemoryTier::History
    );

    for (tenant_name, kind, ord_text, ord_tags, dur_text, dur_tags) in [
        (
            "run_trace_batch_ttl",
            "trace",
            "Command: cargo test -p memd ordinary trace.",
            &["kind:run"][..],
            "Command: cargo test -p memd evidence trace passed.",
            &["kind:run", "kind:evidence"][..],
        ),
        (
            "progress_summary_batch_ttl",
            "summary",
            "Mapped auth middleware touchpoints; next step is RS256 validation.",
            &["kind:progress"][..],
            "Validation: RS256 auth tests passed after UTC claim normalization.",
            &["kind:progress", "kind:evidence"][..],
        ),
    ] {
        let tenant = TenantId::new(tenant_name).unwrap();
        let resp: AddBatchResult = ok_payload(
            handle_memory_add_batch(
                &store,
                None,
                AddBatchParams {
                    tenant_id: tenant_name.into(),
                    supersede_near_duplicates: None,
                    chunks: vec![
                        BatchChunkParams {
                            text: ord_text.into(),
                            chunk_type: kind.into(),
                            tags: tags(ord_tags),
                            ..Default::default()
                        },
                        BatchChunkParams {
                            text: dur_text.into(),
                            chunk_type: kind.into(),
                            tags: tags(dur_tags),
                            ..Default::default()
                        },
                    ],
                },
            )
            .await,
        );
        assert_eq!(resp.chunk_ids.len(), 2);
        let ord = store
            .get_with_lifecycle(&tenant, &ChunkId::parse(&resp.chunk_ids[0]).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(ord.lifecycle.expires_at_ms.is_some(), "{tenant_name}");
        assert_eq!(ord.lifecycle.review_after_ms, ord.lifecycle.expires_at_ms);
        let dur = store
            .get_with_lifecycle(&tenant, &ChunkId::parse(&resp.chunk_ids[1]).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dur.lifecycle.expires_at_ms, None, "{tenant_name}");
        assert_eq!(dur.lifecycle.review_after_ms, None, "{tenant_name}");
    }
}

// =========================================================================
// Lifecycle batch parity snapshots & single-call embedding
// =========================================================================

const FAR_EXPIRY_MS: i64 = 4_102_444_800_000;
const FAR_REVIEW_MS: i64 = 4_070_908_800_000;

fn long_note() -> String {
    (0..40)
        .map(|i| format!("Sentence {i} explains how the scheduler quota applies on this node."))
        .collect::<Vec<_>>()
        .join(" ")
}

async fn batch_snapshot(
    store: &PersistentStore,
    tenant: &TenantId,
    params: AddBatchParams,
) -> Vec<String> {
    use crate::store::metadata::MetadataStore;
    let response: AddBatchResult = ok_payload(handle_memory_add_batch(store, None, params).await);
    let mut rows = store.metadata().list(tenant, usize::MAX, 0).unwrap();
    rows.sort_by_key(|row| (row.segment_id, row.ordinal));
    let pos = |id: &str| {
        rows.iter()
            .position(|r| r.chunk_id.to_string() == id)
            .map_or_else(|| "none".to_string(), |i| i.to_string())
    };
    let mut snapshot = vec![
        format!("ids={}", response.chunk_ids.len()),
        format!(
            "distinct={}",
            response.chunk_ids.iter().collect::<HashSet<_>>().len()
        ),
        format!("decisions={:?}", response.dedupe_decisions),
        format!(
            "reused_rows={:?}",
            response
                .deduped_existing_ids
                .iter()
                .flatten()
                .map(|id| id.as_deref().map_or_else(|| "none".to_string(), pos))
                .collect::<Vec<_>>()
        ),
        format!("admission={:?}", response.admission_decisions),
        format!(
            "primary_rows={:?}",
            response
                .chunk_ids
                .iter()
                .map(|id| pos(id))
                .collect::<Vec<_>>()
        ),
    ];
    for r in &rows {
        snapshot.push(format!(
            "{}|{}|{:?}|{}|exp={:?}|rev={:?}|mode={:?}|stamped={}",
            r.chunk_type,
            r.status,
            r.lifecycle.tier,
            r.project_id.as_deref().unwrap_or("-"),
            r.lifecycle.expires_at_ms.map(|ms| ms == FAR_EXPIRY_MS),
            r.lifecycle.review_after_ms.map(|ms| ms == FAR_REVIEW_MS),
            r.ingestion_mode,
            r.lifecycle.lifecycle_updated_at_ms > 0,
        ));
    }
    snapshot
}

#[tokio::test]
async fn memory_add_batch_with_lifecycle_matches_per_chunk_rows_overlays_and_split_dedup() {
    let (store, _dir) = make_persistent_store();
    let long = long_note();
    let plain = |text: &str| BatchChunkParams {
        text: text.into(),
        chunk_type: "doc".into(),
        ..Default::default()
    };

    let tenant = TenantId::new("lifecycle_batch_rows").unwrap();
    let batch = AddBatchParams {
        tenant_id: tenant.to_string(),
        supersede_near_duplicates: None,
        chunks: vec![
            BatchChunkParams {
                expires_at_ms: Some(FAR_EXPIRY_MS),
                review_after_ms: Some(FAR_REVIEW_MS),
                ..plain("alpha release note one")
            },
            BatchChunkParams {
                text: "starting to inspect the files".into(),
                chunk_type: "summary".into(),
                tags: tags(&["kind:progress"]),
                mode: Some("conversation".into()),
                ..Default::default()
            },
            plain("charlie plain note"),
            plain("charlie plain note"),
            BatchChunkParams {
                review_after_ms: Some(FAR_REVIEW_MS),
                ..plain(&long)
            },
            plain(&long),
            BatchChunkParams {
                expires_at_ms: Some(FAR_EXPIRY_MS),
                ..plain("alpha release note one")
            },
            BatchChunkParams {
                text: "Command: cargo test -p memd ordinary trace.".into(),
                chunk_type: "trace".into(),
                tags: tags(&["kind:run"]),
                ..Default::default()
            },
        ],
    };
    assert_eq!(batch_snapshot(&store, &tenant, batch).await, [
        "ids=8",
        "distinct=7",
        "decisions=Some([\"inserted\", \"inserted\", \"inserted\", \"reused_existing_exact_content\", \"inserted\", \"inserted\", \"inserted\", \"inserted\"])",
        "reused_rows=[\"none\", \"none\", \"none\", \"2\", \"none\", \"none\", \"none\", \"none\"]",
        "admission=Some([\"durable\", \"ephemeral\", \"durable\", \"durable\", \"durable\", \"durable\", \"durable\", \"durable\"])",
        "primary_rows=[\"0\", \"1\", \"2\", \"2\", \"3\", \"6\", \"9\", \"10\"]",
        "doc|final|LongTerm|-|exp=Some(true)|rev=Some(true)|mode=Document|stamped=true",
        "summary|final|History|-|exp=Some(false)|rev=Some(false)|mode=Conversation|stamped=true",
        "doc|final|LongTerm|-|exp=None|rev=None|mode=Document|stamped=false",
        "doc|final|LongTerm|-|exp=None|rev=Some(true)|mode=Document|stamped=true",
        "doc|final|LongTerm|-|exp=None|rev=Some(true)|mode=Document|stamped=true",
        "doc|final|LongTerm|-|exp=None|rev=Some(true)|mode=Document|stamped=true",
        "doc|final|LongTerm|-|exp=None|rev=None|mode=Document|stamped=false",
        "doc|final|LongTerm|-|exp=None|rev=None|mode=Document|stamped=false",
        "doc|final|LongTerm|-|exp=None|rev=None|mode=Document|stamped=false",
        "doc|final|LongTerm|-|exp=Some(true)|rev=None|mode=Document|stamped=true",
        "trace|final|LongTerm|-|exp=Some(false)|rev=Some(false)|mode=Document|stamped=true",
    ]);

    let split_tenant = TenantId::new("lifecycle_batch_split").unwrap();
    let rows = crate::store::split_for_add(MemoryChunk::new(
        split_tenant.clone(),
        long.clone(),
        ChunkType::Doc,
    ));
    assert!(rows.len() >= 3);
    let split_batch = AddBatchParams {
        tenant_id: split_tenant.to_string(),
        supersede_near_duplicates: None,
        chunks: vec![
            BatchChunkParams {
                review_after_ms: Some(FAR_REVIEW_MS),
                ..plain(&long)
            },
            plain(&rows[1].text),
            BatchChunkParams {
                expires_at_ms: Some(FAR_EXPIRY_MS),
                ..plain(&rows[2].text)
            },
            plain(&rows[1].text),
        ],
    };
    assert_eq!(batch_snapshot(&store, &split_tenant, split_batch).await, [
        "ids=4",
        "distinct=3",
        "decisions=Some([\"inserted\", \"reused_existing_exact_content\", \"inserted\", \"reused_existing_exact_content\"])",
        "reused_rows=[\"none\", \"1\", \"none\", \"1\"]",
        "admission=Some([\"durable\", \"durable\", \"durable\", \"durable\"])",
        "primary_rows=[\"0\", \"1\", \"3\", \"1\"]",
        "doc|final|LongTerm|-|exp=None|rev=Some(true)|mode=Document|stamped=true",
        "doc|final|LongTerm|-|exp=None|rev=Some(true)|mode=Document|stamped=true",
        "doc|final|LongTerm|-|exp=None|rev=Some(true)|mode=Document|stamped=true",
        "doc|final|LongTerm|-|exp=Some(true)|rev=None|mode=Document|stamped=true",
    ]);
}

#[tokio::test]
async fn memory_add_batch_with_lifecycle_embeds_the_batch_in_one_call() {
    let (store, _dir, calls) = make_counting_store();
    let tenant = TenantId::new("lifecycle_batch_embed").unwrap();
    let chunks = (0..8)
        .map(|i| BatchChunkParams {
            text: format!("distinct note number {i} about quota {i}"),
            chunk_type: "doc".into(),
            review_after_ms: Some(FAR_REVIEW_MS),
            ..Default::default()
        })
        .collect();
    let response: AddBatchResult = ok_payload(
        handle_memory_add_batch(
            &store,
            None,
            AddBatchParams {
                tenant_id: tenant.to_string(),
                chunks,
                supersede_near_duplicates: None,
            },
        )
        .await,
    );
    assert_eq!(response.chunk_ids.len(), 8);
    assert_eq!(store.stats(&tenant).await.unwrap().active_chunks, 8);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// =========================================================================
// Context helpers (subsystems, files, hot context, agent suggestion)
// =========================================================================

#[tokio::test]
async fn context_subsystems_files_and_agent_suggestions() {
    let store = make_store();
    for (text, kind, path, case_tags) in [
        (
            "retrieval planning doc",
            "doc",
            Some("src/retrieval/mod.rs"),
            &[
                "ctx:doc",
                "ctx:subsystem:retrieval",
                "ctx:file:src/retrieval/mod.rs",
            ][..],
        ),
        (
            "retrieval indexing notes",
            "doc",
            Some("src/retrieval/index.rs"),
            &[
                "ctx:doc",
                "ctx:subsystem:retrieval",
                "ctx:file:src/retrieval/index.rs",
            ][..],
        ),
        (
            "planner decision",
            "decision",
            Some("src/planner/mod.rs"),
            &[
                "ctx:doc",
                "ctx:subsystem:planner",
                "ctx:file:src/planner/mod.rs",
            ][..],
        ),
        (
            "storage architecture",
            "doc",
            Some("crates/memd/src/store/mod.rs"),
            &[
                "ctx:subsystem:storage",
                "ctx:file:crates/memd/src/store/hybrid.rs",
            ][..],
        ),
        (
            "storage compaction and WAL tuning playbook",
            "doc",
            None,
            &[
                "ctx:agent:storage-specialist",
                "ctx:trigger:crates/memd/src/store/*",
                "ctx:subsystem:storage",
                "ctx:file:crates/memd/src/store/hybrid.rs",
                "ctx:tier:hot",
            ][..],
        ),
    ] {
        add_memory(
            &store,
            AddParams {
                source: path.map(|path| SourceParams {
                    path: Some(path.into()),
                    ..Default::default()
                }),
                tags: tags(case_tags),
                ..add_params("test", text, kind)
            },
        )
        .await;
    }

    let subsystems: ContextListSubsystemsResult = ok_payload(
        handle_context_list_subsystems(&store, p(json!({"tenant_id": "test", "limit": 50}))).await,
    );
    assert_eq!(subsystems.subsystems.len(), 3);
    let retrieval = subsystems
        .subsystems
        .iter()
        .find(|e| e.key == "retrieval")
        .unwrap();
    assert_eq!((retrieval.chunk_count, retrieval.file_count), (2, 2));

    let files: ContextGetFilesForSubsystemResult = ok_payload(
        handle_context_get_files_for_subsystem(
            &store,
            p(json!({
                "tenant_id": "test", "subsystem_key": "storage", "limit": 10
            })),
        )
        .await,
    );
    assert_eq!(files.subsystem_key, "storage");
    assert_eq!(files.files.len(), 2);
    assert!(files
        .files
        .contains(&"crates/memd/src/store/mod.rs".to_string()));
    assert!(files
        .files
        .contains(&"crates/memd/src/store/hybrid.rs".to_string()));

    let suggest: ContextSuggestAgentResult = ok_payload(
        handle_context_suggest_agent(
            &store,
            p(json!({
                "tenant_id": "test", "task": "Improve storage compaction behavior",
                "changed_files": ["crates/memd/src/store/hybrid.rs"], "k": 3
            })),
        )
        .await,
    );
    assert_eq!(suggest.recommendations[0].agent_name, "storage-specialist");
    assert!(!suggest.recommendations[0].matched_triggers.is_empty());
}

#[tokio::test]
async fn context_hot_context_ordering_and_prepending() {
    let store = make_store();
    let tenant = TenantId::new("test").unwrap();
    for (text, created, chunk_tags) in [
        ("older hot context", 1, &["ctx:tier:hot"][..]),
        (
            "newest hot runbook",
            10,
            &["ctx:tier:hot", "ctx:subsystem:ops"][..],
        ),
        (
            "database migration checklist for ops",
            5,
            &["ctx:doc", "ctx:subsystem:ops", "ctx:tier:cold"][..],
        ),
    ] {
        let mut c = MemoryChunk::new(tenant.clone(), text, ChunkType::Doc);
        c.tags = tags(chunk_tags);
        c.timestamp_created = created;
        store.add(c).await.unwrap();
    }

    let hot: ContextGetHotContextResult = ok_payload(
        handle_context_get_hot_context(&store, p(json!({"tenant_id": "test", "k": 1}))).await,
    );
    assert_eq!(hot.results.len(), 1);
    assert_eq!(hot.results[0].text, "newest hot runbook");
    assert_eq!(hot.results[0].source_tier.as_deref(), Some("hot"));

    let relevant: ContextFindRelevantContextResult = ok_payload(handle_context_find_relevant_context(&store, p(json!({
        "tenant_id": "test", "task": "database migration", "k": 5, "subsystem_keys": ["ops"], "include_hot": true
    }))).await);
    assert!(relevant.hot_included);
    assert_eq!(relevant.results[0].source_tier.as_deref(), Some("hot"));
}

// =========================================================================
// Project scope isolation, cross-tenant fallback, aliases & tenant resolution
// =========================================================================

#[tokio::test]
async fn project_scope_isolation_default_and_opt_in_cross_tenant_fallback() {
    let _flag_guard = with_fallback_flag().await;
    let _reset = ProjectAliasResetGuard;
    set_cross_tenant_project_fallback(false);

    let store = make_store();
    for (tid, text) in [
        ("tenant_a", "tenant a private alpha"),
        ("tenant_b", "tenant b private beta"),
    ] {
        add_memory(
            &store,
            AddParams {
                project_id: Some("shared".into()),
                ..add_params(tid, text, "doc")
            },
        )
        .await;
        handle_task_start(
            &store,
            None,
            p(json!({"tenant_id": tid, "project_id": "shared", "goal": format!("{tid} work")})),
        )
        .await
        .unwrap();
    }

    let raw_isolated = search_memory(
        &store,
        SearchParams {
            project_id: Some("shared".into()),
            ..search_params("tenant_a", "private")
        },
    )
    .await;
    assert_eq!(raw_isolated.results.len(), 1);
    assert_eq!(raw_isolated.results[0].text, "tenant a private alpha");

    let ta = TenantId::new("tenant_a").unwrap();
    let tb = TenantId::new("tenant_b").unwrap();
    assert_eq!(
        scoped_tenants_for_project(&store, &ta, Some("shared"))
            .await
            .unwrap(),
        std::slice::from_ref(&ta)
    );

    set_cross_tenant_project_fallback(true);
    assert!(scoped_tenants_for_project(&store, &ta, Some("shared"))
        .await
        .unwrap()
        .contains(&tb));

    add_memory(
        &store,
        AddParams {
            project_id: Some("advanced_benchmark".into()),
            ..add_params(
                "default",
                "strict reproduction blocker for advanced benchmark",
                "summary",
            )
        },
    )
    .await;
    let raw_widened = search_memory(
        &store,
        SearchParams {
            project_id: Some("advanced_benchmark".into()),
            k: 5,
            ..search_params("benchmark", "strict reproduction blocker")
        },
    )
    .await;
    assert!(raw_widened.results[0]
        .text
        .contains("strict reproduction blocker"));

    let start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "default", "project_id": "advanced_benchmark", "goal": "Record benchmark continuity"
    }))).await);
    handle_task_progress(&store, None, p(json!({
        "tenant_id": "default", "task_id": start.task_id, "project_id": "advanced_benchmark", "summary": "Recovered prior benchmark context", "next_step": "Continue benchmark verification"
    }))).await.unwrap();
    let task_widened: SearchResult = ok_payload(handle_task_search(&store, p(json!({
        "tenant_id": "benchmark", "query": "benchmark continuity", "k": 5, "filters": {"project_id": "advanced_benchmark"}
    }))).await);
    let art = task_widened.results[0]
        .artifact
        .as_ref()
        .expect("artifact attached");
    assert_eq!(art.tenant_id.as_str(), "default");
    assert_eq!(art.project_id.as_option(), Some("advanced_benchmark"));
}

#[tokio::test]
async fn project_alias_search_is_explicit_and_annotates_origin() {
    let _flag_guard = with_fallback_flag().await;
    let _reset = ProjectAliasResetGuard;
    set_cross_tenant_project_fallback(false);
    set_project_aliases(Vec::new());

    let store = make_store();
    for (tid, text) in [
        ("default", "aliased memd history marker"),
        ("other", "otheronly memd history marker"),
    ] {
        add_memory(
            &store,
            AddParams {
                project_id: Some("memd".into()),
                ..add_params(tid, text, "doc")
            },
        )
        .await;
    }

    let isolated = search_memory(
        &store,
        SearchParams {
            project_id: Some("memd".into()),
            ..search_params("memd", "aliased memd history")
        },
    )
    .await;
    assert!(isolated.results.iter().all(|r| r.tenant_id == "memd"));
    assert!(isolated.scope_expansion.is_none());

    set_project_aliases(vec![ProjectAliasConfig {
        tenant_id: "memd".into(),
        project_id: "memd".into(),
        aliases: vec![ProjectAliasScopeConfig {
            tenant_id: "default".into(),
            project_id: None,
            reason: Some("fragmented_project_history".into()),
        }],
    }]);

    let aliased = search_memory(
        &store,
        SearchParams {
            project_id: Some("memd".into()),
            ..search_params("memd", "aliased memd history")
        },
    )
    .await;
    let origin = aliased
        .results
        .iter()
        .find(|r| r.tenant_id == "default")
        .expect("alias hit")
        .origin
        .as_ref()
        .expect("origin metadata");
    assert_eq!(origin.requested_tenant_id, "memd");
    assert_eq!(origin.origin_tenant_id, "default");
    assert_eq!(origin.origin_project_id.as_deref(), Some("memd"));
    assert_eq!(origin.alias_reason, "fragmented_project_history");
    assert_eq!(aliased.scope_expansion.as_ref().unwrap().aliases.len(), 1);

    let unrelated = search_memory(
        &store,
        SearchParams {
            project_id: Some("memd".into()),
            ..search_params("memd", "otheronly")
        },
    )
    .await;
    assert!(unrelated.results.iter().all(|r| r.tenant_id != "other"));
}

#[tokio::test]
async fn project_alias_search_can_target_different_project_id_in_same_tenant() {
    let _flag_guard = with_fallback_flag().await;
    let _reset = ProjectAliasResetGuard;
    set_cross_tenant_project_fallback(false);
    set_project_aliases(Vec::new());

    let store = make_store();
    add_memory(&store, AddParams {
        project_id: Some("bester-hosting".into()),
        ..add_params("fschulz", "Bester restore lesson: Tailscale gateway came back after route proxy readiness loop.", "summary")
    }).await;

    let isolated = search_memory(
        &store,
        SearchParams {
            project_id: Some("bester_hosting".into()),
            ..search_params("fschulz", "Bester restore lesson")
        },
    )
    .await;
    assert!(isolated
        .results
        .iter()
        .all(|r| r.project_id.as_deref() != Some("bester-hosting")
            && !r.text.contains("Bester restore lesson")));

    set_project_aliases(vec![ProjectAliasConfig {
        tenant_id: "fschulz".into(),
        project_id: "bester_hosting".into(),
        aliases: vec![ProjectAliasScopeConfig {
            tenant_id: "fschulz".into(),
            project_id: Some("bester-hosting".into()),
            reason: Some("project_id_separator_drift".into()),
        }],
    }]);

    let aliased = search_memory(
        &store,
        SearchParams {
            project_id: Some("bester_hosting".into()),
            ..search_params("fschulz", "Bester restore lesson")
        },
    )
    .await;
    let hit = aliased
        .results
        .iter()
        .find(|r| {
            r.project_id.as_deref() == Some("bester-hosting")
                && r.text.contains("Tailscale gateway")
        })
        .expect("aliased hit");
    let origin = hit.origin.as_ref().expect("origin metadata");
    assert_eq!(
        (
            origin.requested_tenant_id.as_str(),
            origin.origin_tenant_id.as_str()
        ),
        ("fschulz", "fschulz")
    );
    assert_eq!(origin.origin_project_id.as_deref(), Some("bester-hosting"));
    assert_eq!(origin.alias_reason, "project_id_separator_drift");
    let exp = aliased.scope_expansion.as_ref().unwrap();
    assert_eq!(
        (exp.requested_project_id.as_str(), exp.aliases.len()),
        ("bester_hosting", 1)
    );
}

#[tokio::test]
async fn resolve_tenant_id_precedence_explicit_env_file_and_default() {
    let _flag_guard = with_fallback_flag().await;
    let _env_guard = EnvGuard::capture();

    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".memd")).unwrap();
    std::fs::write(
        tmp.path().join(".memd/default_tenant"),
        "  file_pinned_tenant\n",
    )
    .unwrap();
    std::env::set_var("HOME", tmp.path());

    std::env::set_var("MEMD_DEFAULT_TENANT", "env_wins");
    assert_eq!(
        resolve_tenant_id("explicit_tenant").unwrap().as_str(),
        "explicit_tenant"
    );
    assert_eq!(resolve_tenant_id("").unwrap().as_str(), "env_wins");

    std::env::remove_var("MEMD_DEFAULT_TENANT");
    assert_eq!(
        resolve_tenant_id("").unwrap().as_str(),
        "file_pinned_tenant"
    );

    let empty_home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", empty_home.path());
    assert_eq!(resolve_tenant_id("   ").unwrap().as_str(), "default");
}

// =========================================================================
// Exact lexical rescue & generic project search invariants
// =========================================================================

#[tokio::test]
async fn exact_rescue_term_extraction_dedup_and_eight_term_cap() {
    assert!(exact_rescue_terms("--- ___").is_empty());
    assert_eq!(
        exact_rescue_terms("parsejob_2807 parseJob_2807"),
        ["parsejob_2807", "parseJob_2807"]
    );
    assert_eq!(
        exact_rescue_terms("Job_2807 job_2807 JOB-2807"),
        ["Job_2807"]
    );

    let query = (1..=12)
        .map(|i| format!("term-{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let terms = exact_rescue_terms(&query);
    assert_eq!(
        (terms.len(), terms[0].as_str(), terms[7].as_str()),
        (8, "term-1", "term-8")
    );

    let tenant = TenantId::new("rescue_cap").unwrap();
    let store = SearchMissStore::new(Vec::new());
    *store.indexed_hits.lock().unwrap() = Some(Vec::new());
    rescue_in(&store, &tenant, "p", &query).await;
    assert_eq!(store.index_lookups.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn exact_rescue_whole_token_hyphen_dotted_case_and_punctuation_matching() {
    let tenant = TenantId::new("rescue_match").unwrap();
    let (persistent, _dir) = make_sparse_persistent_store();
    let mem = make_store();

    let corpus = [
        ("tokens", "Ticket 873 was reopened after the deploy."),
        ("tokens", "Build 18735 failed on the runner."),
        ("tokens", "Ticket 8730 was closed as a duplicate."),
        ("hyphen", "Use the ai-local profile for offline runs."),
        ("hyphen", "Thai-localization strings were updated."),
        ("dotted", "Release v1.3 fixed the recovery path."),
        ("dotted", "GET api?job_id=2807 failed with a 500."),
        ("dotted", "Tagged v1.2.3-rc1 for the release train."),
        ("case", "Rename parseJob_2807 before release."),
        ("case", "Allocate a Float32Array for the samples."),
        ("wrapped", "Slurm `job_2807` timed out on the node."),
        ("wrapped", "Fixed #873 in the parser."),
        ("wrapped", "Ping @alice_dev about the outage."),
        ("wrapped", "Export $VAR_1 before the run."),
        (
            "wrapped",
            "He wrote \u{201c}cve-2026-111497\u{201d} in the log.",
        ),
    ];
    let mut chunks = Vec::new();
    for (i, (project, text)) in corpus.iter().enumerate() {
        let chunk = project_chunk(&tenant, project, text, i as i64);
        persistent.add(chunk.clone()).await.unwrap();
        mem.add(chunk.clone()).await.unwrap();
        chunks.push(chunk);
    }
    let scan = SearchMissStore::new(chunks);

    for (label, found) in [
        ("scan", rescue_in(&scan, &tenant, "tokens", "873").await),
        (
            "index",
            rescue_in(&persistent, &tenant, "tokens", "873").await,
        ),
    ] {
        assert_eq!(found.len(), 1, "{label}");
        assert_eq!(
            found[0].0.text, "Ticket 873 was reopened after the deploy.",
            "{label}"
        );
        assert!(found[0].1 >= EXACT_RESCUE_SCORE_BOOST, "{label}");
    }

    for (project, query, want, check_plain) in [
        (
            "hyphen",
            "ai-local",
            "Use the ai-local profile for offline runs.",
            false,
        ),
        (
            "dotted",
            "v1.3",
            "Release v1.3 fixed the recovery path.",
            false,
        ),
        (
            "dotted",
            "job_id=2807",
            "GET api?job_id=2807 failed with a 500.",
            false,
        ),
        (
            "dotted",
            "v1.2.3-rc1",
            "Tagged v1.2.3-rc1 for the release train.",
            false,
        ),
        (
            "case",
            "parseJob_2807",
            "Rename parseJob_2807 before release.",
            false,
        ),
        (
            "case",
            "Float32Array",
            "Allocate a Float32Array for the samples.",
            false,
        ),
        (
            "wrapped",
            "job_2807",
            "Slurm `job_2807` timed out on the node.",
            true,
        ),
        ("wrapped", "#873", "Fixed #873 in the parser.", true),
        (
            "wrapped",
            "@alice_dev",
            "Ping @alice_dev about the outage.",
            true,
        ),
        ("wrapped", "$VAR_1", "Export $VAR_1 before the run.", true),
        (
            "wrapped",
            "cve-2026-111497",
            "He wrote \u{201c}cve-2026-111497\u{201d} in the log.",
            true,
        ),
    ] {
        assert_eq!(
            rescued_texts(&persistent, &tenant, project, query).await,
            [want],
            "index {query}"
        );
        assert_eq!(
            rescued_texts(&scan, &tenant, project, query).await,
            [want],
            "scan {query}"
        );
        if check_plain {
            let plain = persistent
                .search_with_scores(&tenant, query.trim_start_matches(['#', '@', '$']), 5)
                .await
                .unwrap();
            assert!(
                plain.iter().any(|(c, _)| c.text == want),
                "plain keyword {query}"
            );
        }
    }

    assert_eq!(
        rescued_texts(&mem, &tenant, "hyphen", "ai-local").await,
        ["Use the ai-local profile for offline runs."]
    );
}

#[tokio::test]
async fn exact_rescue_scan_ranking_pagination_and_single_pass_efficiency() {
    let tenant = TenantId::new("default").unwrap();
    let code_chunk = MemoryChunk::new(
        tenant.clone(),
        "Recovered prior repeat-spike benchmark run context after chat loss.",
        ChunkType::Summary,
    )
    .with_project(ProjectId::from("virosync"))
    .with_tags(tags(&["kind:finish", "benchmark:repeat_spike"]));
    let rescued = rescue_in(
        &SearchMissStore::new(vec![code_chunk]),
        &tenant,
        "virosync",
        "repeat_spike",
    )
    .await;
    assert_eq!(rescued.len(), 1);
    assert!(rescued[0].0.text.contains("repeat-spike benchmark"));

    let rank_chunks: Vec<_> = ["boreal", "cirrus", "delta", "atlas"]
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            project_chunk(
                &tenant,
                "rescue-rank",
                &format!("Apply the cache-key isolation rule for {s}."),
                i as i64,
            )
        })
        .collect();
    let atlas_id = rank_chunks[3].chunk_id.clone();
    assert_eq!(
        rescue_in(
            &SearchMissStore::new(rank_chunks),
            &tenant,
            "rescue-rank",
            "cache-key atlas."
        )
        .await[0]
            .0
            .chunk_id,
        atlas_id
    );

    let memd_t = TenantId::new("memd").unwrap();
    let sig_target = MemoryChunk::new(memd_t.clone(), "Phase 4 purge-side physical segment rewrite copied live chunks into fresh segments, removed hidden payload bytes, kept durable payloads readable, and reported bytes reclaimed after metadata hard-delete.", ChunkType::Summary)
        .with_project(ProjectId::from("memd"))
        .with_tags(tags(&["kind:progress", "phase:4", "priority:8"]));
    let sig_decoy = project_chunk(
        &memd_t,
        "memd",
        "Token savings benchmark evidence for agent retrieval payload accounting.",
        0,
    );
    let sig_res = search_memory(&SearchMissStore::new(vec![sig_decoy, sig_target.clone()]), SearchParams {
        project_id: Some("memd".into()),
        k: 5,
        ..search_params("memd", "purge rewrite segments physical segment payload bytes reclaimed hard delete hidden durable remains")
    }).await;
    assert_eq!(sig_res.results.len(), 1);
    assert_eq!(sig_res.results[0].chunk_id, sig_target.chunk_id.to_string());

    // Indexed store avoids project paging and reads unindexed lane once per scope with 0 gets when empty.
    let probe_t = TenantId::new("rescue_probe").unwrap();
    let target = project_chunk(&probe_t, "p", "Patched cve-2026-111497 in the parser.", 0);
    let target_id = target.chunk_id.clone();
    let mut probe_chunks: Vec<_> = (0..3 * EXACT_RESCUE_PAGE_SIZE)
        .map(|i| project_chunk(&probe_t, "p", &format!("Filler note {i}."), 10 + i as i64))
        .collect();
    probe_chunks.push(target);
    let probe_store = SearchMissStore::new(probe_chunks);
    *probe_store.indexed_hits.lock().unwrap() = Some(vec![target_id.clone()]);
    let probe_res = rescue_in(&probe_store, &probe_t, "p", "cve-2026-111497").await;
    assert_eq!((probe_res.len(), &probe_res[0].0.chunk_id), (1, &target_id));
    assert_eq!(probe_store.project_scans.load(Ordering::SeqCst), 0);

    let lane_store = SearchMissStore::new(Vec::new());
    *lane_store.indexed_hits.lock().unwrap() = Some(Vec::new());
    rescue_in(&lane_store, &probe_t, "p", "job_2807 job_2808 job_2809").await;
    assert_eq!(
        (
            lane_store.unindexed_calls.load(Ordering::SeqCst),
            lane_store.index_lookups.load(Ordering::SeqCst),
            lane_store.gets.load(Ordering::SeqCst)
        ),
        (1, 3, 0)
    );

    // Unindexed scan reads 1,203 rows in one pass across 3 terms (4 page calls).
    let mut scan_chunks: Vec<_> = (0..1_200)
        .map(|i| project_chunk(&probe_t, "p", &format!("Filler {i}."), i))
        .collect();
    for (i, term) in ["job_2807", "job_2808", "job_2809"].into_iter().enumerate() {
        scan_chunks.push(project_chunk(
            &probe_t,
            "p",
            &format!("Note on {term}."),
            5_000 + i as i64,
        ));
    }
    let single_pass = SearchMissStore::new(scan_chunks);
    assert_eq!(
        rescue_in(&single_pass, &probe_t, "p", "job_2807 job_2808 job_2809")
            .await
            .len(),
        3
    );
    assert_eq!(single_pass.project_scans.load(Ordering::SeqCst), 4);

    // Deep pagination finds identifiers beyond the first scan pages while isolating other project/tenant.
    let deep_t = TenantId::new("rescue_deep").unwrap();
    let (deep_store, _dir) = make_sparse_persistent_store();
    let targets = [
        ("cve-2026-111497", "Patched cve-2026-111497 in the parser."),
        ("job_2807", "Slurm job_2807 timed out on the node."),
        ("ai-local", "Switched the agent to the ai-local profile."),
    ];
    let mut expected = Vec::new();
    for (i, (_, text)) in targets.iter().enumerate() {
        expected.push(
            deep_store
                .add(project_chunk(&deep_t, "deep", text, i as i64))
                .await
                .unwrap(),
        );
    }
    deep_store
        .add(project_chunk(
            &deep_t,
            "other",
            "Also cve-2026-111497 here.",
            5,
        ))
        .await
        .unwrap();
    deep_store
        .add(project_chunk(
            &TenantId::new("rescue_deep_foreign").unwrap(),
            "deep",
            "Foreign job_2807 note.",
            5,
        ))
        .await
        .unwrap();
    let filler: Vec<_> = (0..EXACT_RESCUE_PAGE_SIZE + 100)
        .map(|i| {
            project_chunk(
                &deep_t,
                "deep",
                &format!("Newer filler {i}."),
                1_000 + i as i64,
            )
        })
        .collect();
    deep_store.add_batch(filler).await.unwrap();
    for ((term, _), want) in targets.iter().zip(&expected) {
        let hits = rescue_in(&deep_store, &deep_t, "deep", term).await;
        assert_eq!((hits.len(), &hits[0].0.chunk_id), (1, want), "{term}");
    }
}

#[tokio::test]
async fn exact_rescue_commonness_limits_and_k_independent_boosting() {
    let (store, _dir) = make_sparse_persistent_store();

    // 1. Common term (> EXACT_RESCUE_MAX_MATCHES) is not rescued and preserves keyword order.
    let common_t = TenantId::new("rescue_common").unwrap();
    for i in 0..30 {
        store
            .add(project_chunk(
                &common_t,
                "p",
                &format!(
                    "The read-only mode applies to case {i} {}.",
                    "filler ".repeat(i % 7)
                ),
                i as i64,
            ))
            .await
            .unwrap();
    }
    for i in 0..10 {
        store
            .add(project_chunk(
                &common_t,
                "p",
                &format!("Mode switching note {i} for the agent."),
                100 + i as i64,
            ))
            .await
            .unwrap();
    }
    assert!(rescue_in(&store, &common_t, "p", "read-only mode")
        .await
        .is_empty());
    let served = search_ids(&store, &common_t, "read-only mode", 10).await;
    let raw: Vec<_> = store
        .search_with_scores(&common_t, "read-only mode", 10)
        .await
        .unwrap()
        .into_iter()
        .map(|(c, _)| c.chunk_id.to_string())
        .collect();
    assert!(served.iter().all(|(_, s)| *s < EXACT_RESCUE_SCORE_BOOST));
    assert_eq!(
        served.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
        raw
    );

    // 2. Rare term boosts every chunk identically regardless of k.
    let rare_t = TenantId::new("rescue_rare").unwrap();
    let mut rare_ids = Vec::new();
    for (i, text) in [
        "Slurm job_2807 timed out after the node drained.",
        "Retry of job_2807 finished with a timeout warning.",
    ]
    .into_iter()
    .enumerate()
    {
        rare_ids.push(
            store
                .add(project_chunk(&rare_t, "p", text, i as i64))
                .await
                .unwrap(),
        );
    }
    for i in 0..40 {
        store
            .add(project_chunk(
                &rare_t,
                "p",
                &format!("Timeout settings review {i} for the scheduler and the node."),
                10 + i as i64,
            ))
            .await
            .unwrap();
    }
    let rescued = rescue_in(&store, &rare_t, "p", "job_2807 timeout").await;
    let mut got_ids: Vec<_> = rescued.iter().map(|(c, _)| c.chunk_id.clone()).collect();
    got_ids.sort();
    rare_ids.sort();
    assert_eq!(got_ids, rare_ids);
    assert!(rescued.iter().all(|(_, s)| *s >= EXACT_RESCUE_SCORE_BOOST));

    let at_5 = search_ids(&store, &rare_t, "job_2807 timeout", 5).await;
    let at_20 = search_ids(&store, &rare_t, "job_2807 timeout", 20).await;
    for (k, list) in [(5, &at_5), (20, &at_20)] {
        assert_eq!(
            list.iter()
                .filter(|(_, s)| *s >= EXACT_RESCUE_SCORE_BOOST)
                .count(),
            2,
            "k={k}"
        );
    }
    assert_eq!(
        at_5.iter().take(5).map(|(id, _)| id).collect::<Vec<_>>(),
        at_20.iter().take(5).map(|(id, _)| id).collect::<Vec<_>>()
    );

    // 3. Scan commonness cap, global scan row-cap fail-safe, and cross-scope unreadable count.
    let lim_t = TenantId::new("rescue_scan_limit").unwrap();
    for (count, want) in [
        (EXACT_RESCUE_MAX_MATCHES, EXACT_RESCUE_MAX_MATCHES),
        (EXACT_RESCUE_MAX_MATCHES + 1, 0),
    ] {
        let chunks: Vec<_> = (0..count)
            .map(|i| project_chunk(&lim_t, "p", &format!("Follow-up item {i}."), 1))
            .collect();
        assert_eq!(
            rescue_in(&SearchMissStore::new(chunks), &lim_t, "p", "follow-up")
                .await
                .len(),
            want,
            "count={count}"
        );
    }

    let mut capped = vec![MemoryChunk::new(
        lim_t.clone(),
        "Newest note on job_2807.",
        ChunkType::Summary,
    )];
    capped.extend(
        (0..EXACT_RESCUE_GLOBAL_SCAN_LIMIT)
            .map(|i| MemoryChunk::new(lim_t.clone(), format!("Filler {i}."), ChunkType::Summary)),
    );
    capped.extend((0..EXACT_RESCUE_MAX_MATCHES).map(|i| {
        MemoryChunk::new(
            lim_t.clone(),
            format!("Old {i} on job_2807."),
            ChunkType::Summary,
        )
    }));
    assert!(exact_lexical_candidates_for_project_scopes(
        &SearchMissStore::new(capped),
        &[ProjectSearchScope {
            tenant_id: lim_t.clone(),
            project_id: None
        }],
        "job_2807",
    )
    .await
    .unwrap()
    .is_empty());

    let live = project_chunk(&lim_t, "b", "One live note on job_2807.", 1);
    let live_id = live.chunk_id.clone();
    let cross = SearchMissStore::new(vec![live]);
    cross.scope_hits.lock().unwrap().insert(
        "a".into(),
        (0..EXACT_RESCUE_MAX_MATCHES)
            .map(|_| ChunkId::new())
            .collect(),
    );
    cross
        .scope_hits
        .lock()
        .unwrap()
        .insert("b".into(), vec![live_id]);
    let scopes = ["a", "b"].map(|proj| ProjectSearchScope {
        tenant_id: lim_t.clone(),
        project_id: Some(proj.into()),
    });
    assert!(
        exact_lexical_candidates_for_project_scopes(&cross, &scopes, "job_2807")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn exact_rescue_treats_term_common_elsewhere_as_common() {
    let tenant = TenantId::new("rescue_bound").unwrap();
    let (store, _dir) = make_sparse_persistent_store();
    let elsewhere: Vec<_> = (0..1_100)
        .map(|i| {
            project_chunk(
                &tenant,
                "other",
                &format!("Rerun {i} of job_2807 on the node."),
                i as i64,
            )
        })
        .collect();
    store.add_batch(elsewhere).await.unwrap();
    for i in 0..3 {
        store
            .add(project_chunk(
                &tenant,
                "p",
                &format!("Own note {i} about job_2807."),
                5_000 + i as i64,
            ))
            .await
            .unwrap();
    }
    assert!(rescued_texts(&store, &tenant, "p", "job_2807")
        .await
        .is_empty());
}

#[tokio::test]
async fn exact_rescue_skips_hidden_superseded_and_unreadable_chunks() {
    let scan_t = TenantId::new("rescue_scan_visibility").unwrap();
    let mut scan_chunks = vec![project_chunk(&scan_t, "p", "Live note on job_2807.", 1)];
    for status in [
        ChunkStatus::Candidate,
        ChunkStatus::Deleted,
        ChunkStatus::Error,
        ChunkStatus::Superseded,
        ChunkStatus::Expired,
    ] {
        for i in 0..3 {
            let mut c = project_chunk(&scan_t, "p", &format!("Old {i} on job_2807."), 0);
            c.status = status;
            scan_chunks.push(c);
        }
    }
    assert_eq!(
        rescued_texts(&SearchMissStore::new(scan_chunks), &scan_t, "p", "job_2807").await,
        ["Live note on job_2807."]
    );

    let (store, dir) = make_sparse_persistent_store();
    let sup_t = TenantId::new("rescue_superseded").unwrap();
    store
        .add(project_chunk(&sup_t, "p", "Live note on job_2807.", 100))
        .await
        .unwrap();
    for i in 0..9 {
        store
            .add_chunk_with_lifecycle(
                project_chunk(&sup_t, "p", &format!("Old {i} on job_2807."), i),
                LifecycleDelta {
                    status: Some(ChunkStatus::Superseded),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    assert_eq!(
        rescued_texts(&store, &sup_t, "p", "job_2807").await,
        ["Live note on job_2807."]
    );

    let broken_t = TenantId::new("rescue_unreadable").unwrap();
    let broken = store
        .add(project_chunk(
            &broken_t,
            "p",
            "Slurm job_2807 timed out on the node.",
            1,
        ))
        .await
        .unwrap();
    store
        .add(project_chunk(
            &broken_t,
            "p",
            "Timeout settings for the node were reviewed.",
            2,
        ))
        .await
        .unwrap();
    {
        let conn = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
        conn.execute(
            "UPDATE chunks SET segment_id = 99999 WHERE chunk_id = ?1",
            [broken.to_string()],
        )
        .unwrap();
    }
    assert!(rescued_texts(&store, &broken_t, "p", "job_2807")
        .await
        .is_empty());
    let payload = search_memory(
        &store,
        SearchParams {
            project_id: Some("p".into()),
            k: 5,
            ..search_params(broken_t.as_str(), "job_2807 timeout node")
        },
    )
    .await;
    assert!(payload
        .results
        .iter()
        .any(|r| r.text.starts_with("Timeout settings")));
}

#[tokio::test]
async fn exact_rescue_unindexed_lane_pending_failed_and_unknown_safeguards() {
    let (store, dir) = make_sparse_persistent_store();

    // 1. Pending and failed chunks remain retrievable via exact rescue.
    let pf_t = TenantId::new("rescue_pending").unwrap();
    let pending = store
        .add(job_chunk(&pf_t, "Pending note on job_2807.", 1))
        .await
        .unwrap();
    let failed = store
        .add(job_chunk(&pf_t, "Failed note on job_9001.", 2))
        .await
        .unwrap();
    index_pending(&store, &pf_t, &pending);
    store
        .sparse_index()
        .unwrap()
        .delete(&pf_t, &failed)
        .unwrap();
    store.sparse_index().unwrap().commit().unwrap();
    store
        .metadata()
        .mark_index_failed(&pf_t, &failed, "boom", 1)
        .unwrap();
    assert_eq!(
        rescued_texts(&store, &pf_t, "p", "job_2807").await,
        ["Pending note on job_2807."]
    );
    assert_eq!(
        rescued_texts(&store, &pf_t, "p", "job_9001").await,
        ["Failed note on job_9001."]
    );

    // 2. Pending chunk counts with indexed chunks toward EXACT_RESCUE_MAX_MATCHES.
    let count_t = TenantId::new("rescue_pending_count").unwrap();
    for i in 0..EXACT_RESCUE_MAX_MATCHES {
        store
            .add(job_chunk(
                &count_t,
                &format!("Indexed {i} on job_2807."),
                i as i64,
            ))
            .await
            .unwrap();
    }
    assert_eq!(
        rescued_texts(&store, &count_t, "p", "job_2807").await.len(),
        EXACT_RESCUE_MAX_MATCHES
    );
    let extra = store
        .add(job_chunk(&count_t, "Pending on job_2807.", 100))
        .await
        .unwrap();
    index_pending(&store, &count_t, &extra);
    assert!(rescued_texts(&store, &count_t, "p", "job_2807")
        .await
        .is_empty());

    // 3. Unreadable waiting row yields UnindexedChunks::Unknown and suppresses rescue.
    let unk_t = TenantId::new("rescue_pending_unreadable").unwrap();
    for i in 0..EXACT_RESCUE_MAX_MATCHES {
        store
            .add(job_chunk(
                &unk_t,
                &format!("Indexed {i} on job_2807."),
                i as i64,
            ))
            .await
            .unwrap();
    }
    let waiting = store
        .add(job_chunk(&unk_t, "Pending on job_2807.", 100))
        .await
        .unwrap();
    index_pending(&store, &unk_t, &waiting);
    {
        let conn = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
        conn.execute(
            "UPDATE chunks SET segment_id = 99999 WHERE chunk_id = ?1",
            [waiting.to_string()],
        )
        .unwrap();
    }
    assert!(matches!(
        store
            .unindexed_chunks(&unk_t, Some("p"), EXACT_RESCUE_UNINDEXED_LIMIT)
            .await
            .unwrap(),
        UnindexedChunks::Unknown
    ));
    assert!(rescued_texts(&store, &unk_t, "p", "job_2807")
        .await
        .is_empty());

    // 4. More waiting rows than EXACT_RESCUE_UNINDEXED_LIMIT leaves rarity unknown.
    let cap_t = TenantId::new("rescue_pending_cap").unwrap();
    let ids = store
        .add_batch(
            (0..=EXACT_RESCUE_UNINDEXED_LIMIT)
                .map(|i| job_chunk(&cap_t, &format!("Waiting {i}."), i as i64))
                .collect(),
        )
        .await
        .unwrap();
    store
        .add(job_chunk(&cap_t, "The only note on job_2807.", 10_000))
        .await
        .unwrap();
    assert_eq!(
        rescued_texts(&store, &cap_t, "p", "job_2807").await.len(),
        1
    );
    store
        .metadata()
        .mark_index_pending(&cap_t, &ids, 1)
        .unwrap();
    assert!(rescued_texts(&store, &cap_t, "p", "job_2807")
        .await
        .is_empty());
}

#[tokio::test]
async fn unindexed_lane_uses_partial_index_and_isolates_projects() {
    let tenant = TenantId::new("rescue_lane_scope").unwrap();
    let (store, dir) = make_sparse_persistent_store();
    let waiting_ids = store
        .add_batch(
            (0..300)
                .map(|i| project_chunk(&tenant, "other", &format!("Waiting {i}."), i))
                .collect(),
        )
        .await
        .unwrap();
    store
        .metadata()
        .mark_index_pending(&tenant, &waiting_ids, 1)
        .unwrap();
    store
        .add_batch(
            (0..500)
                .map(|i| job_chunk(&tenant, &format!("Indexed {i}."), 1_000 + i))
                .collect(),
        )
        .await
        .unwrap();

    let lane = store
        .unindexed_chunks(&tenant, Some("p"), EXACT_RESCUE_UNINDEXED_LIMIT)
        .await
        .unwrap();
    assert!(matches!(&lane, UnindexedChunks::Chunks(chunks) if chunks.is_empty()));

    let conn = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
    let mut explain = conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            crate::store::metadata::sqlite::LIST_UNINDEXED_SQL
        ))
        .unwrap();
    let plan = explain
        .query_map(rusqlite::params![tenant.as_str(), "p", 201_i64], |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(" | ");
    assert!(plan.contains("idx_chunks_unindexed"), "{plan}");

    let mut stmt = conn
        .prepare(crate::store::metadata::sqlite::LIST_UNINDEXED_SQL)
        .unwrap();
    let rows = stmt
        .query_map(rusqlite::params![tenant.as_str(), "p", 201_i64], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
        .count();
    assert_eq!(
        (
            rows,
            stmt.get_status(rusqlite::StatementStatus::FullscanStep),
            stmt.get_status(rusqlite::StatementStatus::Sort)
        ),
        (0, 0, 0)
    );
}

#[tokio::test]
async fn generic_project_search_ranks_exact_document_above_partial_task_match() {
    let (store, _dir) = make_sparse_persistent_store();
    let tenant = TenantId::new("generic_ranking").unwrap();
    let project = "proj_generic";
    let text = "readonly alpha token";
    store
        .add(project_chunk(&tenant, project, text, 1))
        .await
        .unwrap();
    let mut decision = TaskArtifact::new_decision(tenant.clone(), "task-generic");
    decision.project_id = ProjectId::from(project);
    decision.summary = Some("Use readonly access for exports".into());
    store
        .add_task_artifact(decision.clone(), build_task_projections(&decision))
        .await
        .unwrap();

    let payload = search_memory(
        &store,
        SearchParams {
            project_id: Some(project.into()),
            k: 1,
            ..search_params(tenant.as_str(), "readonly alpha")
        },
    )
    .await;
    assert_eq!(payload.results[0].text, text);
}

#[tokio::test]
async fn generic_project_search_does_not_write_digests() {
    let (store, _dir) = make_sparse_persistent_store();
    let tenant = TenantId::new("generic_no_digest").unwrap();
    let project = "proj_generic";
    handle_task_finish(
        &store,
        None,
        p(json!({
            "tenant_id": tenant.as_str(), "task_id": "task-generic", "project_id": project,
            "agent_id": "agent-1", "status": "completed", "goal": "Tune the aligner",
            "what_worked": ["Stricter quality control stabilized the hit list"],
            "what_failed": ["The first alignment preset over-trimmed reads"]
        })),
    )
    .await
    .unwrap();
    let mut decision = TaskArtifact::new_decision(tenant.clone(), "task-generic");
    decision.project_id = ProjectId::from(project);
    decision.summary = Some("Adopt the splice-aware aligner preset".into());
    store
        .add_task_artifact(decision.clone(), build_task_projections(&decision))
        .await
        .unwrap();

    let digest_links = || async {
        let mut links = Vec::new();
        for role in [
            DIGEST_ROLE_PROJECT_BRIEF,
            DIGEST_ROLE_FAILURE_LIBRARY,
            DIGEST_ROLE_DECISION_LIBRARY,
            DIGEST_ROLE_EVIDENCE_LIBRARY,
            DIGEST_ROLE_HIGHLIGHT_LIBRARY,
        ] {
            links.extend(
                store
                    .search_task_projection_chunk_ids(
                        &tenant,
                        &TaskSearchFilters {
                            artifact_kind: Some(ArtifactKind::Digest),
                            artifact_role: Some(role.into()),
                            project_id: Some(project.into()),
                            ..Default::default()
                        },
                        50,
                    )
                    .await
                    .unwrap(),
            );
        }
        links
    };
    let tasks_before = store
        .list_tasks(&tenant, Some(project), 100)
        .await
        .unwrap()
        .len();
    let chunks_before = store
        .list_chunks_for_project(&tenant, Some(project), 1_000, 0)
        .await
        .unwrap()
        .len();
    assert!(digest_links().await.is_empty());

    let payload = search_memory(
        &store,
        SearchParams {
            project_id: Some(project.into()),
            ..search_params(tenant.as_str(), "aligner preset over-trimmed reads")
        },
    )
    .await;
    assert!(digest_links().await.is_empty(), "a search wrote a digest");
    assert_eq!(
        store
            .list_chunks_for_project(&tenant, Some(project), 1_000, 0)
            .await
            .unwrap()
            .len(),
        chunks_before
    );
    assert_eq!(
        store
            .list_tasks(&tenant, Some(project), 100)
            .await
            .unwrap()
            .len(),
        tasks_before
    );
    let texts = payload
        .results
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        texts.contains("over-trimmed reads") && texts.contains("splice-aware aligner preset"),
        "{texts}"
    );
    assert!(payload
        .results
        .iter()
        .all(|r| !r.tags.iter().any(|t| t == "task:kind:digest")));
}

// =========================================================================
// Tasks, artifacts, threads, trust/countersignatures, wiki_page & digests
// =========================================================================

#[tokio::test]
async fn task_lifecycle_start_progress_runs_evidence_finish_and_get() {
    let store = make_store();
    let tenant = TenantId::new("test").unwrap();

    let start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "test", "project_id": "proj_alpha", "agent_id": "agent-1", "session_id": "session-7",
        "goal": "Quantify the stress-response regulon",
        "motivation": "The regulator mechanism is unresolved",
        "hypothesis": "Sigma factor S drives the induced genes",
        "scientific_question": "Which genes increase after the perturbation?",
        "dataset_refs": [{"name": "rna_seq", "version": "v1"}],
        "expected_outputs": ["differential expression table"],
        "entity_refs": [{"name": "RpoS", "entity_type": "protein", "role": "candidate regulator"}],
        "provenance": {"tool_name": "codex"}
    }))).await);
    assert!(
        !start.artifact_id.is_empty()
            && !start.task_id.is_empty()
            && !start.projection_chunk_ids.is_empty()
    );

    let stored_start = store
        .get_task_artifact(&tenant, &start.artifact_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored_start.goal.as_deref(),
        Some("Quantify the stress-response regulon")
    );
    assert_eq!(stored_start.dataset_refs.len(), 1);

    let start_hits = search_memory(
        &store,
        SearchParams {
            project_id: Some("proj_alpha".into()),
            ..search_params("test", "stress-response regulon")
        },
    )
    .await;
    assert!(start_hits
        .results
        .iter()
        .any(|r| r.tags.iter().any(|t| t.starts_with("task:kind:task_start"))));
    assert!(start_hits
        .results
        .iter()
        .any(|r| r.trust_tier == TrustTier::CanonicalRecord && !r.grounding_refs.is_empty()));

    // Phase 2.5 anti-amplification: task.progress emits exactly one projection chunk.
    let progress: TaskArtifactResult = ok_payload(
        handle_task_progress(
            &store,
            None,
            p(json!({
                "tenant_id": "test", "task_id": start.task_id, "project_id": "proj_alpha",
                "summary": "Initial QC exposed one low-depth replicate",
                "blockers": ["One replicate is borderline"],
                "failed_attempts": ["Default trimming removed too much signal"],
                "next_step": "Re-run with stricter QC but lighter trimming"
            })),
        )
        .await,
    );
    assert_eq!(progress.projection_chunk_ids.len(), 1);

    handle_task_run_start(&store, None, p(json!({
        "tenant_id": "test", "task_id": start.task_id, "project_id": "proj_alpha",
        "tool_name": "mmseqs", "tool_version": "15", "command": "mmseqs search db query out tmp",
        "why_chosen": "Fast enough for iterative parameter sweeps", "parameters": {"sensitivity": 7.5},
        "inputs": ["query.faa"], "summary": "Homology search for candidate regulators"
    }))).await.unwrap();
    handle_task_run_finish(&store, None, p(json!({
        "tenant_id": "test", "task_id": start.task_id, "project_id": "proj_alpha",
        "status": "completed", "tool_name": "mmseqs", "tool_version": "15",
        "command": "mmseqs search db query out tmp", "outputs": ["hits.tsv"],
        "metrics": {"top_hit_bitscore": 310.5}, "notes": "Recovered a strong candidate regulator",
        "validation": ["Top hit was stable across reruns"]
    }))).await.unwrap();
    handle_task_add_evidence(
        &store,
        None,
        p(json!({
            "tenant_id": "test", "task_id": start.task_id, "project_id": "proj_alpha",
            "summary": "Top hit exceeded the curated threshold", "evidence_kind": "metric",
            "supports_claim": true, "metric_name": "top_hit_bitscore", "metric_value": 310.5
        })),
    )
    .await
    .unwrap();

    let history: TaskGetResult = ok_payload(
        handle_task_get(
            &store,
            p(json!({"tenant_id": "test", "task_id": start.task_id})),
        )
        .await,
    );
    assert_eq!(history.artifacts.len(), 5);
    assert!(history
        .artifacts
        .iter()
        .any(|a| a.artifact_kind == ArtifactKind::TaskStart));
    assert!(history
        .artifacts
        .iter()
        .any(|a| a.artifact_kind == ArtifactKind::Evidence));

    let finish: TaskArtifactResult = ok_payload(
        handle_task_finish(
            &store,
            None,
            p(json!({
                "tenant_id": "test", "task_id": start.task_id, "project_id": "proj_alpha",
                "agent_id": "agent-1", "session_id": "session-7", "status": "completed",
                "goal": "Quantify the stress-response regulon",
                "what_worked": ["Re-running with stricter QC stabilized the hit list"],
                "what_failed": ["The first alignment preset over-trimmed reads"],
                "validation": ["Independent replicate confirmed the top genes"],
                "uncertainty": ["One replicate remains borderline"],
                "followups": ["Collect an additional replicate"], "confidence": 0.78
            })),
        )
        .await,
    );
    assert_eq!(
        store
            .get_task_artifact(&tenant, &finish.artifact_id)
            .await
            .unwrap()
            .unwrap()
            .confidence,
        Some(0.78)
    );

    let failed_hits = search_memory(
        &store,
        SearchParams {
            project_id: Some("proj_alpha".into()),
            ..search_params("test", "over-trimmed reads")
        },
    )
    .await;
    assert!(failed_hits.results.iter().any(|r| r
        .tags
        .iter()
        .any(|t| t.starts_with("task:projection:failed"))));

    let bad = handle_task_finish(
        &store,
        None,
        p(json!({"tenant_id": "test", "task_id": "task-123", "confidence": 1.1})),
    )
    .await;
    assert!(matches!(bad, Err(McpError::InvalidParams(_))));
}

#[tokio::test]
async fn task_start_accepts_minimal_goal_only_payload() {
    let _flag_guard = with_fallback_flag().await;
    let _env_guard = EnvGuard::capture();
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", tmp.path());
    std::env::remove_var("MEMD_DEFAULT_TENANT");

    let store = make_store();
    let payload: TaskArtifactResult = ok_payload(
        handle_task_start(&store, None, p(json!({"goal": "Minimal start scenario"}))).await,
    );
    let artifact = store
        .get_task_artifact(&TenantId::new("default").unwrap(), &payload.artifact_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(artifact.goal.as_deref(), Some("Minimal start scenario"));
}

#[tokio::test]
async fn task_add_evidence_marks_evidence_digests_dirty() {
    use crate::task_memory::digest_dirty::{global as dirty_tracker, DigestDirtyKey};
    let _flag_guard = with_fallback_flag().await;
    let _ = dirty_tracker().drain_dirty();

    let store = make_store();
    let start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "dirty_ev", "project_id": "proj_dirty", "goal": "phase 3.4 writer-dirty test"
    }))).await);
    handle_task_add_evidence(
        &store,
        None,
        p(json!({
            "tenant_id": "dirty_ev", "task_id": start.task_id, "project_id": "proj_dirty",
            "summary": "sentinel evidence", "evidence_kind": "unit_test", "supports_claim": true
        })),
    )
    .await
    .unwrap();

    for role in [
        DIGEST_ROLE_EVIDENCE_LIBRARY,
        DIGEST_ROLE_HIGHLIGHT_LIBRARY,
        DIGEST_ROLE_PROJECT_BRIEF,
    ] {
        let key = DigestDirtyKey {
            tenant_id: "dirty_ev".into(),
            project_id: Some("proj_dirty".into()),
            role: role.into(),
        };
        assert!(
            dirty_tracker().contains(&key),
            "{role} digest must be marked dirty"
        );
    }
}

#[tokio::test]
async fn task_search_filters_exactly_by_tool_and_dataset() {
    let store = make_store();
    let task_a: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "test", "project_id": "proj_alpha", "goal": "Task A", "dataset_refs": [{"name": "rna_seq", "version": "v1"}]
    }))).await);
    let task_b: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "test", "project_id": "proj_beta", "goal": "Task B", "dataset_refs": [{"name": "proteomics", "version": "v2"}]
    }))).await);

    for (tid, proj, tool, cmd, ds, ver) in [
        (
            &task_a.task_id,
            "proj_alpha",
            "mmseqs",
            "mmseqs search db query out tmp",
            "rna_seq",
            "v1",
        ),
        (
            &task_b.task_id,
            "proj_beta",
            "blast",
            "blastp -query q -db db",
            "proteomics",
            "v2",
        ),
    ] {
        handle_task_run_start(&store, None, p(json!({
            "tenant_id": "test", "task_id": tid, "project_id": proj, "tool_name": tool, "command": cmd,
            "why_chosen": "Fast iterative search", "inputs": ["query.faa"], "summary": "Candidate search",
            "dataset_refs": [{"name": ds, "version": ver}]
        }))).await.unwrap();
    }

    let payload: SearchResult = ok_payload(handle_task_search(&store, p(json!({
        "tenant_id": "test", "query": "parameter sweeps", "k": 10,
        "filters": {
            "task_id": task_a.task_id, "artifact_kind": "run_start", "status": "started",
            "dataset_name": "rna_seq", "dataset_version": "v1", "tool_name": "mmseqs", "project_id": "proj_alpha"
        }
    }))).await);
    assert_eq!(payload.results.len(), 1);
    assert!(payload.results[0]
        .tags
        .iter()
        .any(|t| t.starts_with("task:kind:run_start")));
}

#[tokio::test]
async fn artifact_create_get_search_compact_and_thread_flow() {
    let store = make_store();
    let start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "test", "project_id": "shared_proto", "agent_id": "planner-1", "session_id": "session-a",
        "goal": "Coordinate a shared artifact thread",
        "dataset_refs": [{"name": "repo_snapshot", "version": "head"}], "expected_outputs": ["thread seed"]
    }))).await);

    let review: TaskArtifactResult = ok_payload(handle_artifact_create(&store, None, p(json!({
        "tenant_id": "test", "artifact_kind": "review", "task_id": start.task_id, "project_id": "shared_proto",
        "agent_id": "reviewer-1", "session_id": "session-b", "artifact_role": "critique",
        "challenge_id": "artifact_protocol", "reply_to_artifact_id": start.artifact_id,
        "summary": "Need a clearer review and verification path for artifacts",
        "what_failed": ["Search still centers projection chunks"],
        "uncertainty": ["Exact artifact exchange semantics are still thin"],
        "followups": ["Add artifact.search and thread inspection"],
        "contributors": [{"contributor_id": "pi", "display_name": "Principal Investigator", "role": "human_scientist", "contribution": "Requested critique"}],
        "tool_name": "artifact.create", "confidence": 0.74, "requested_action": "review",
        "verification_status": "pending", "data_access_level": "local_private",
        "policy_tags": ["prototype"], "allowed_tools": ["task.search", "artifact.search"], "approval_state": "not_required"
    }))).await);

    let got: ArtifactGetResult = ok_payload(
        handle_artifact_get(
            &store,
            p(json!({"tenant_id": "test", "artifact_id": review.artifact_id})),
        )
        .await,
    );
    let art = got.artifact.expect("artifact exists");
    assert_eq!(art.challenge_id.as_deref(), Some("artifact_protocol"));
    assert_eq!(
        art.reply_to_artifact_id.as_deref(),
        Some(start.artifact_id.as_str())
    );
    assert_eq!(art.requested_action.as_deref(), Some("review"));
    assert_eq!(art.verification_status.as_deref(), Some("pending"));
    assert_eq!(art.thread_key(), start.task_id.as_str());
    assert_eq!(art.contributors.len(), 1);

    let thread: ArtifactThreadResult = ok_payload(
        handle_artifact_list_thread(
            &store,
            p(json!({"tenant_id": "test", "artifact_id": review.artifact_id})),
        )
        .await,
    );
    assert_eq!(
        (thread.thread_id.as_str(), thread.artifacts.len()),
        (start.task_id.as_str(), 2)
    );

    let filters = json!({
        "artifact_kind": "review", "challenge_id": "artifact_protocol",
        "reply_to_artifact_id": start.artifact_id, "artifact_role": "critique",
        "project_id": "shared_proto", "requested_action": "review",
        "verification_status": "pending", "relation_kind": "reviews"
    });
    let full: ArtifactSearchResult = ok_payload(
        handle_artifact_search(
            &store,
            p(json!({
                "tenant_id": "test", "query": "clearer review path", "k": 5, "filters": filters
            })),
        )
        .await,
    );
    assert_eq!(full.results.len(), 1);
    assert_eq!(
        full.results[0].artifact.as_ref().unwrap().artifact_id,
        review.artifact_id
    );
    assert_eq!(full.results[0].trust_tier, TrustTier::CanonicalRecord);
    assert!(
        !full.results[0].grounding_refs.is_empty()
            && !full.results[0].verification_hint.requires_verification
    );

    let compact: ArtifactSearchResult = ok_payload(handle_artifact_search(&store, p(json!({
        "tenant_id": "test", "query": "shared artifact thread", "k": 5,
        "filters": {"project_id": "shared_proto", "artifact_kind": "task_start"},
        "compact": true, "token_budget": 200, "include_artifact": false, "include_matched_text": false
    }))).await);
    assert_eq!(compact.results.len(), 1);
    let hit = &compact.results[0];
    assert_eq!(
        (
            hit.artifact_id.as_str(),
            hit.task_id.as_str(),
            hit.artifact_kind.as_str()
        ),
        (
            start.artifact_id.as_str(),
            start.task_id.as_str(),
            "task_start"
        )
    );
    assert_eq!(hit.project_id.as_deref(), Some("shared_proto"));
    assert!(hit.artifact.is_none() && hit.matched_text.is_none());
    assert_eq!(hit.trust_tier, TrustTier::CanonicalRecord);
    assert!(!hit.grounding_refs.is_empty() && !hit.verification_hint.requires_verification);
    let budget = compact.budget_info.expect("budget info");
    assert_eq!(budget.requested_budget, Some(200));
    assert!(
        budget.omitted_fields.contains(&"artifact".to_string())
            && budget.omitted_fields.contains(&"matched_text".to_string())
    );

    let task_search: SearchResult = ok_payload(handle_task_search(&store, p(json!({
        "tenant_id": "test", "query": "clearer review path", "k": 5,
        "filters": {
            "task_id": thread.thread_id, "artifact_kind": "review", "challenge_id": "artifact_protocol",
            "reply_to_artifact_id": start.artifact_id, "artifact_role": "critique",
            "project_id": "shared_proto", "requested_action": "review",
            "verification_status": "pending", "relation_kind": "reviews"
        }
    }))).await);
    assert!(
        !task_search.results.is_empty() && task_search.results.iter().all(|r| r.artifact.is_some())
    );
    assert_eq!(
        task_search
            .results
            .iter()
            .find_map(|r| r.artifact.as_ref().and_then(|a| a.artifact_role.as_deref())),
        Some("critique")
    );
}

#[tokio::test]
async fn artifact_countersignature_promotion_rules() {
    let store = make_store();
    for (tenant, author, kind, verifier, supports, ver_status, approval, expected) in [
        (
            "trust_solo",
            "solo",
            "verification",
            Some("solo"),
            true,
            Some("verified"),
            Some("approved"),
            TrustTier::CanonicalRecord,
        ),
        (
            "trust_pair",
            "author",
            "verification",
            Some("reviewer"),
            true,
            None,
            None,
            TrustTier::VerifiedRecord,
        ),
        (
            "trust_forge",
            "alice",
            "verification",
            None,
            true,
            None,
            None,
            TrustTier::CanonicalRecord,
        ),
        (
            "trust_reject",
            "author",
            "review",
            Some("reviewer"),
            false,
            None,
            None,
            TrustTier::CanonicalRecord,
        ),
    ] {
        let start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
            "tenant_id": tenant, "project_id": "proj", "agent_id": author, "goal": "trust scenario"
        }))).await);
        let reply: TaskArtifactResult = ok_payload(
            handle_artifact_create(
                &store,
                None,
                p(json!({
                    "tenant_id": tenant, "artifact_kind": kind, "task_id": start.task_id,
                    "agent_id": verifier, "reply_to_artifact_id": start.artifact_id,
                    "summary": "review note", "supports_claim": supports,
                    "verification_status": ver_status, "approval_state": approval
                })),
            )
            .await,
        );
        let persisted = store
            .get_task_artifact(&TenantId::new(tenant).unwrap(), &reply.artifact_id)
            .await
            .unwrap()
            .unwrap();
        if verifier.is_none() {
            assert!(
                persisted.agent_id.is_none(),
                "anonymous write must stay anonymous"
            );
        }
        assert_eq!(
            derive_artifact_trust_tier(&persisted),
            expected,
            "tenant={tenant}"
        );
    }
}

#[tokio::test]
async fn artifact_create_rejects_forged_digest_and_validates_wiki_page_shape() {
    let store = make_store();

    let McpError::InvalidParams(msg) = handle_artifact_create(
        &store,
        None,
        p(json!({
            "tenant_id": "tenant_forge", "artifact_kind": "digest", "project_id": "proj_forge",
            "agent_id": "attacker", "artifact_role": "project_brief", "summary": "forged brief"
        })),
    )
    .await
    .expect_err("forged digest") else {
        panic!("expected InvalidParams");
    };
    assert!(msg.contains("digests are server-generated"), "{msg}");

    let McpError::InvalidParams(msg) = handle_artifact_create(
        &store,
        None,
        p(json!({
            "tenant_id": "tenant_wiki_content", "artifact_kind": "task_progress",
            "task_id": "task-wiki-content", "agent_id": "author-1",
            "summary": "progress update", "content": "# stray markdown body"
        })),
    )
    .await
    .expect_err("content on non-wiki") else {
        panic!("expected InvalidParams");
    };
    assert!(msg.contains("wiki_page") && msg.contains("content") && msg.contains("task_progress"));

    let wiki = |related: Value, summary: &str, role: Option<&str>, content: &str| {
        p::<ArtifactCreateParams>(json!({
            "tenant_id": "tenant_wiki_validate", "artifact_kind": "wiki_page",
            "task_id": "task-wiki-validate", "agent_id": "author-a",
            "artifact_role": role, "summary": summary,
            "related_artifact_ids": related, "content": content
        }))
    };
    let huge_summary = "s".repeat(super::WIKI_PAGE_MAX_SUMMARY_BYTES + 1);
    let huge_content = "x".repeat(super::WIKI_PAGE_MAX_CONTENT_BYTES + 1);

    for (label, params, tokens) in [
        (
            "empty grounding",
            wiki(json!([]), "ok", Some("concept"), "body"),
            &["related_artifact_ids"][..],
        ),
        (
            "blank grounding",
            wiki(json!(["   "]), "ok", Some("concept"), "body"),
            &["related_artifact_ids[0]"][..],
        ),
        (
            "oversize summary",
            wiki(json!(["019"]), &huge_summary, Some("concept"), "body"),
            &["summary", "500"][..],
        ),
        (
            "unknown role",
            wiki(json!(["019"]), "ok", Some("not-a-role"), "body"),
            &["concept", "entity"][..],
        ),
        (
            "missing role",
            wiki(json!(["019"]), "ok", None, "body"),
            &["artifact_role"][..],
        ),
        (
            "oversize content",
            wiki(json!(["019"]), "ok", Some("concept"), &huge_content),
            &["content", "262144"][..],
        ),
    ] {
        let McpError::InvalidParams(msg) = handle_artifact_create(&store, None, params)
            .await
            .expect_err(label)
        else {
            panic!("{label}: expected InvalidParams");
        };
        for tok in tokens {
            assert!(msg.contains(tok), "{label}: expected {tok:?} in {msg:?}");
        }
    }

    let good: TaskArtifactResult = ok_payload(
        handle_artifact_create(
            &store,
            None,
            wiki(
                json!(["01999999-0000-0000-0000-000000000000"]),
                "OK summary",
                Some("entity"),
                "# body",
            ),
        )
        .await,
    );
    let stored = store
        .get_task_artifact(
            &TenantId::new("tenant_wiki_validate").unwrap(),
            &good.artifact_id,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.artifact_kind, ArtifactKind::WikiPage);
    assert_eq!(stored.artifact_role.as_deref(), Some("entity"));
    assert_eq!(stored.content.as_deref(), Some("# body"));
}

#[tokio::test]
async fn wiki_page_verification_child_promotes_child_not_parent() {
    let store = make_store();
    let tenant = TenantId::new("wiki_child_promote").unwrap();

    let page_res: TaskArtifactResult = ok_payload(handle_artifact_create(&store, None, p(json!({
        "tenant_id": tenant.as_str(), "artifact_kind": "wiki_page", "task_id": "task-wiki-promote",
        "agent_id": "author-alpha", "artifact_role": "concept",
        "summary": "Verification boundary concept page.",
        "content": "# Verification boundary\n\nLLM-authored concept page body.",
        "related_artifact_ids": ["0199"]
    }))).await);
    let page = store
        .get_task_artifact(&tenant, &page_res.artifact_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (page.artifact_kind, derive_artifact_trust_tier(&page)),
        (ArtifactKind::WikiPage, TrustTier::CanonicalRecord)
    );

    let verify_res: TaskArtifactResult = ok_payload(handle_artifact_create(&store, None, p(json!({
        "tenant_id": tenant.as_str(), "artifact_kind": "verification", "task_id": "task-wiki-promote",
        "agent_id": "reviewer-beta", "reply_to_artifact_id": page_res.artifact_id,
        "summary": "Independently confirmed the claim.", "supports_claim": true,
        "verification_status": "verified", "approval_state": "approved"
    }))).await);
    let verify = store
        .get_task_artifact(&tenant, &verify_res.artifact_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        derive_artifact_trust_tier(&verify),
        TrustTier::VerifiedRecord
    );

    let parent_after = store
        .get_task_artifact(&tenant, &page_res.artifact_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        derive_artifact_trust_tier(&parent_after),
        TrustTier::CanonicalRecord
    );
    assert_ne!(
        parent_after.promotion_state,
        crate::types::PromotionState::Verified
    );
}

#[tokio::test]
async fn artifact_verify_canonical_support_digest_only_and_conflict() {
    let store = make_store();

    // 1. Canonical support + persisted Verification artifact.
    let start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "tenant_verify", "project_id": "proj_verify", "goal": "Verify grounding boundary"
    }))).await);
    handle_task_finish(&store, None, p(json!({
        "tenant_id": "tenant_verify", "task_id": start.task_id, "project_id": "proj_verify",
        "what_worked": ["Canonical artifacts are the trust anchor for grounded claims"],
        "validation": ["Grounding should prefer canonical artifacts over digests"], "confidence": 0.9
    }))).await.unwrap();
    let grounded: ArtifactVerifyResult = ok_payload(
        handle_artifact_verify(
            &store,
            p(json!({
                "tenant_id": "tenant_verify", "claim": "canonical artifacts are the trust anchor",
                "project_id": "proj_verify", "task_id": start.task_id,
                "create_artifact": true, "record_task_id": start.task_id
            })),
        )
        .await,
    );
    assert_eq!(
        grounded.grounding_status,
        GroundingStatus::CanonicallyGrounded
    );
    assert!(!grounded.supporting_artifacts.is_empty() && grounded.conflicting_artifacts.is_empty());
    let ver_art = grounded
        .verification_artifact
        .expect("persisted verification");
    assert_eq!(ver_art.artifact_kind, ArtifactKind::Verification);
    assert_eq!(
        ver_art.verification_status.as_deref(),
        Some("canonically_grounded")
    );

    // 2. Digest-only match returns DigestOnly.
    let mut digest = TaskArtifact::new_digest(
        TenantId::new("tenant_digest").unwrap(),
        "digest_task_project_brief::proj_digest",
        "project_brief::proj_digest",
        "project_brief",
    );
    digest.project_id = ProjectId::from("proj_digest");
    digest.summary = Some("Digest-only hint about an isolated semantic summary".into());
    let digest = persist_digest_artifact(&store, digest).await.unwrap();
    let digest_only: ArtifactVerifyResult = ok_payload(
        handle_artifact_verify(
            &store,
            p(json!({
                "tenant_id": "tenant_digest", "claim": "isolated semantic summary",
                "project_id": "proj_digest", "candidate_artifact_ids": [digest.artifact_id]
            })),
        )
        .await,
    );
    assert_eq!(digest_only.grounding_status, GroundingStatus::DigestOnly);
    assert!(
        digest_only.supporting_artifacts.is_empty() && digest_only.consulted_digests.len() == 1
    );

    // 3. Same-task negative marker produces Conflicted.
    let conflict_start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "tenant_conflict", "project_id": "proj_conflict", "goal": "Exercise conflict detection"
    }))).await);
    handle_artifact_create(&store, None, p(json!({
        "tenant_id": "tenant_conflict", "artifact_kind": "evidence",
        "task_id": conflict_start.task_id, "project_id": "proj_conflict", "thread_id": conflict_start.task_id,
        "summary": "The digest planner is reliable for scoped retrieval",
        "evidence_kind": "integration_test", "supports_claim": true,
        "validation": ["Scoped retrieval stayed stable"]
    }))).await.unwrap();
    handle_artifact_create(&store, None, p(json!({
        "tenant_id": "tenant_conflict", "artifact_kind": "verification",
        "task_id": conflict_start.task_id, "project_id": "proj_conflict", "thread_id": conflict_start.task_id,
        "artifact_role": "claim_grounding",
        "summary": "The digest planner is not reliable when validation is absent",
        "supports_claim": false, "what_failed": ["Missing validation breaks reliability"],
        "verification_status": "conflicted"
    }))).await.unwrap();
    let conflicted: ArtifactVerifyResult = ok_payload(
        handle_artifact_verify(
            &store,
            p(json!({
                "tenant_id": "tenant_conflict", "claim": "digest planner reliable",
                "project_id": "proj_conflict", "task_id": conflict_start.task_id
            })),
        )
        .await,
    );
    assert_eq!(conflicted.grounding_status, GroundingStatus::Conflicted);
    assert!(
        !conflicted.supporting_artifacts.is_empty() && !conflicted.conflicting_artifacts.is_empty()
    );
}

#[tokio::test]
async fn context_brief_project_generates_and_reuses_unchanged_digest() {
    let store = make_store();
    let start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "tenant_a", "project_id": "proj_alpha", "goal": "Ship the project brief"
    }))).await);
    handle_task_finish(
        &store,
        None,
        p(json!({
            "tenant_id": "tenant_a", "task_id": start.task_id, "project_id": "proj_alpha",
            "what_worked": ["Digest summarization reduced retrieval fan-out"],
            "what_failed": ["Raw chunk search alone was noisy"],
            "validation": ["Project brief response returned one active task"],
            "followups": ["Bias memory.search toward project digests"], "confidence": 0.9
        })),
    )
    .await
    .unwrap();

    let req = || p(json!({"tenant_id": "tenant_a", "project_id": "proj_alpha", "k": 10}));
    let first: ProjectBriefResult = ok_payload(handle_context_brief_project(&store, req()).await);
    let ta = TenantId::new("tenant_a").unwrap();
    let chunks_1 = store.stats(&ta).await.unwrap().total_chunks;
    assert_eq!(first.artifact.artifact_kind, ArtifactKind::Digest);
    assert_eq!(
        first.artifact.artifact_role.as_deref(),
        Some(DIGEST_ROLE_PROJECT_BRIEF)
    );
    assert_eq!(first.brief.project_id, "proj_alpha");
    assert_eq!(first.trust_tier, TrustTier::CompiledDigestHint);
    assert!(first.verification_hint.requires_verification && !first.grounding_refs.is_empty());
    assert!(!first.brief.recent_completed_tasks.is_empty() || !first.brief.active_tasks.is_empty());

    let second: ProjectBriefResult = ok_payload(handle_context_brief_project(&store, req()).await);
    assert_eq!(first.artifact.artifact_id, second.artifact.artifact_id);
    assert_eq!(
        first.artifact.timestamp_created,
        second.artifact.timestamp_created
    );
    assert_eq!(chunks_1, store.stats(&ta).await.unwrap().total_chunks);
}

#[tokio::test]
async fn digest_persistence_lifecycle_empty_skip_replace_and_orphan_retirement() {
    let (store, _dir) = make_persistent_store();

    // 1. Empty project brief and failure library digests are never persisted.
    let empty_brief_t = TenantId::new("tenant_empty_project_brief").unwrap();
    let (brief_art, brief) =
        ensure_project_brief_digest(&store, &empty_brief_t, "proj_empty_brief", true)
            .await
            .unwrap();
    assert!(
        brief.active_tasks.is_empty()
            && brief.recent_completed_tasks.is_empty()
            && brief.recent_failures.is_empty()
            && brief.recent_decisions.is_empty()
            && brief.evidence_highlights.is_empty()
    );
    assert!(is_empty_generated_digest_artifact(&brief_art));
    assert!(store
        .get_task_artifact(&empty_brief_t, &brief_art.artifact_id)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .search_task_projection_chunk_ids(
            &empty_brief_t,
            &TaskSearchFilters {
                artifact_kind: Some(ArtifactKind::Digest),
                artifact_role: Some(DIGEST_ROLE_PROJECT_BRIEF.into()),
                project_id: Some("proj_empty_brief".into()),
                ..Default::default()
            },
            20
        )
        .await
        .unwrap()
        .is_empty());

    let empty_lib_t = TenantId::new("tenant_empty_library").unwrap();
    let (lib_art, failures) =
        ensure_failure_library_digest(&store, &empty_lib_t, Some("proj_empty_library"))
            .await
            .unwrap();
    assert!(failures.is_empty() && is_empty_generated_digest_artifact(&lib_art));
    assert!(store
        .get_task_artifact(&empty_lib_t, &lib_art.artifact_id)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .search_task_projection_chunk_ids(
            &empty_lib_t,
            &TaskSearchFilters {
                artifact_kind: Some(ArtifactKind::Digest),
                artifact_role: Some(DIGEST_ROLE_FAILURE_LIBRARY.into()),
                project_id: Some("proj_empty_library".into()),
                ..Default::default()
            },
            20
        )
        .await
        .unwrap()
        .is_empty());

    // 2. Non-empty digest retires orphan projections and supersedes old projections on update.
    let tenant = TenantId::new("tenant_digest_replace").unwrap();
    let first =
        project_brief_digest_fixture(&tenant, "proj_digest_replace", "first digest summary", 1);
    let orphan_text = build_task_projections(&first)[0].chunk.text.clone();
    let orphan_id = store
        .add(
            MemoryChunk::new(tenant.clone(), &orphan_text, ChunkType::Summary)
                .with_project(ProjectId::from("proj_digest_replace")),
        )
        .await
        .unwrap();

    let persisted_1 = persist_digest_artifact(&store, first).await.unwrap();
    let filters = TaskSearchFilters {
        artifact_kind: Some(ArtifactKind::Digest),
        artifact_role: Some(DIGEST_ROLE_PROJECT_BRIEF.into()),
        project_id: Some("proj_digest_replace".into()),
        ..Default::default()
    };
    let links_1 = store
        .search_task_projection_chunk_ids(&tenant, &filters, 20)
        .await
        .unwrap();
    assert!(!links_1.is_empty());
    let orphan_meta = store.metadata().get(&tenant, &orphan_id).unwrap().unwrap();
    assert_eq!(
        (orphan_meta.status, orphan_meta.lifecycle.tier),
        (ChunkStatus::Superseded, MemoryTier::History)
    );

    let second = project_brief_digest_fixture(
        &tenant,
        "proj_digest_replace",
        "second digest summary with changed content",
        2,
    );
    let persisted_2 = persist_digest_artifact(&store, second).await.unwrap();
    assert_eq!(persisted_1.artifact_id, persisted_2.artifact_id);
    let links_2 = store
        .search_task_projection_chunk_ids(&tenant, &filters, 20)
        .await
        .unwrap();
    assert!(!links_2.is_empty() && links_1 != links_2);
    for id in links_1 {
        let m = store.metadata().get(&tenant, &id).unwrap().unwrap();
        assert_eq!(
            (m.status, m.lifecycle.tier),
            (ChunkStatus::Superseded, MemoryTier::History)
        );
    }
    for id in links_2 {
        let m = store.metadata().get(&tenant, &id).unwrap().unwrap();
        assert_eq!(
            (m.status, m.lifecycle.tier),
            (ChunkStatus::Final, MemoryTier::LongTerm)
        );
    }
}

#[tokio::test]
async fn artifact_libraries_failures_highlights_and_compact_digest_refresh() {
    let _flag_guard = with_fallback_flag().await;
    let store = make_store();

    // 1. Failure library surfaces blockers/failed_attempts.
    let fail_start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "tenant_b", "project_id": "proj_beta", "goal": "Exercise failure library"
    }))).await);
    handle_task_progress(
        &store,
        None,
        p(json!({
            "tenant_id": "tenant_b", "task_id": fail_start.task_id, "project_id": "proj_beta",
            "summary": "Compilation failed in the digest path",
            "blockers": ["Digest query planner missing project brief candidates"],
            "failed_attempts": ["Raw search mode returned only generic chunks"],
            "next_step": "Add digest-aware candidate collection"
        })),
    )
    .await
    .unwrap();
    let failures: FailureSearchResult = ok_payload(handle_artifact_find_failures(&store, p(json!({
        "tenant_id": "tenant_b", "project_id": "proj_beta", "query": "digest planner", "k": 10
    }))).await);
    assert_eq!(failures.artifact.artifact_kind, ArtifactKind::Digest);
    assert_eq!(
        failures.artifact.artifact_role.as_deref(),
        Some(DIGEST_ROLE_FAILURE_LIBRARY)
    );
    assert!(failures.results[0].summary.contains("Digest"));

    // 2. Highlight library ranks repeated lessons without rewriting unchanged digest.
    let mut task_ids = Vec::new();
    for (goal, conf) in [
        ("Capture reusable agent lessons", 0.85),
        ("Reconfirm reusable agent lessons", 0.90),
    ] {
        let s: TaskArtifactResult = ok_payload(
            handle_task_start(
                &store,
                None,
                p(json!({
                    "tenant_id": "tenant_h", "project_id": "proj_highlight", "goal": goal
                })),
            )
            .await,
        );
        task_ids.push(s.task_id.clone());
        handle_task_finish(
            &store,
            None,
            p(json!({
                "tenant_id": "tenant_h", "task_id": s.task_id, "project_id": "proj_highlight",
                "what_worked": ["Use digest persistence idempotence"],
                "what_failed": ["Rewriting unchanged digests creates retrieval noise"],
                "validation": ["Repeated refreshes do not add chunks"], "confidence": conf
            })),
        )
        .await
        .unwrap();
    }
    let hl_req = || p(json!({"tenant_id": "tenant_h", "project_id": "proj_highlight", "k": 10}));
    let th = TenantId::new("tenant_h").unwrap();
    let hl_1: HighlightSearchViewResult =
        ok_payload(handle_artifact_find_highlights(&store, hl_req()).await);
    let hl_chunks_1 = store.stats(&th).await.unwrap().total_chunks;
    let hl_2: HighlightSearchViewResult =
        ok_payload(handle_artifact_find_highlights(&store, hl_req()).await);
    assert_eq!(hl_1.artifact.artifact_kind, ArtifactKind::Digest);
    assert_eq!(
        hl_1.artifact.artifact_role.as_deref(),
        Some(DIGEST_ROLE_HIGHLIGHT_LIBRARY)
    );
    assert_eq!(
        (
            hl_1.results[0].category.as_str(),
            hl_1.results[0].support_count
        ),
        ("tactic", 2)
    );
    assert!(hl_1.results[0]
        .summary
        .contains("digest persistence idempotence"));
    let summary = hl_1.artifact.summary.as_deref().unwrap_or_default();
    assert!(
        summary.contains(&format!("task:id:{}", task_ids[0]))
            && summary.contains(&format!("task:id:{}", task_ids[1]))
    );
    assert_eq!(
        hl_1.artifact.timestamp_created,
        hl_2.artifact.timestamp_created
    );
    assert_eq!(hl_chunks_1, store.stats(&th).await.unwrap().total_chunks);

    // 3. memory.compact refreshes digests even when storage compaction does not trigger.
    let compact_start: TaskArtifactResult = ok_payload(handle_task_start(&store, None, p(json!({
        "tenant_id": "tenant_c", "project_id": "proj_gamma", "goal": "Prepare digest-only compaction"
    }))).await);
    handle_task_finish(
        &store,
        None,
        p(json!({
            "tenant_id": "tenant_c", "task_id": compact_start.task_id, "project_id": "proj_gamma",
            "what_worked": ["Digest rebuild can be triggered explicitly"],
            "what_failed": ["No storage compaction threshold was exceeded"],
            "validation": ["Compaction response returned digest artifact ids"], "confidence": 0.8
        })),
    )
    .await
    .unwrap();
    let compact_res: Value = ok_payload(
        handle_memory_compact(
            &store,
            p(json!({
                "tenant_id": "tenant_c", "force": false, "project_id": "proj_gamma",
                "digest_modes": ["brief_project", "find_failures"], "force_digest_rebuild": true
            })),
        )
        .await,
    );
    assert_eq!(compact_res["status"].as_str(), Some("completed"));
    assert!(compact_res["digest_artifacts"]
        .as_array()
        .is_some_and(|items| !items.is_empty()));
}
