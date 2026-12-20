use super::*;
use crate::embeddings::{Embedder, MockEmbedder};
use crate::retrieval::{RerankerConfig, RerankerMode};
use crate::store::dense::{DenseSearchConfig, DenseSearcher};
use crate::store::hybrid::{HybridConfig, HybridSearcher};
use crate::store::metadata::MetadataStore;
use crate::store::Store;
use crate::task_memory::{build_task_projections, TaskArtifact, TaskSearchFilters};
use crate::types::{ChunkType, ProjectId};
use rusqlite::Connection;
use std::fs;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use tempfile::tempdir;

const MODEL_CAUSE: &str = "model files are missing";

fn current_revision_marker() -> String {
    format!("{}\n", crate::store::sparse_revision::REVISION)
}

fn embedding_revision_marker(data_dir: &Path) -> String {
    fs::read_to_string(data_dir.join("embedding_revision"))
        .unwrap()
        .trim()
        .to_string()
}

fn make_test_store() -> (PersistentStore, tempfile::TempDir) {
    let dir = tempdir().unwrap();
    let config = PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: false,
        backfill_hnsw_on_startup: false,
        ..Default::default()
    };
    let store = PersistentStore::open(config).unwrap();
    (store, dir)
}

fn make_tenant() -> TenantId {
    TenantId::new("test_tenant").unwrap()
}

fn make_chunk(tenant: &TenantId, text: &str) -> MemoryChunk {
    MemoryChunk::new(tenant.clone(), text, ChunkType::Doc)
}

fn make_long_document() -> String {
    "This is a long test sentence that should trigger document chunking behavior. ".repeat(40)
}

fn make_sparse_only_config(data_dir: PathBuf) -> PersistentStoreConfig {
    PersistentStoreConfig {
        data_dir,
        enable_dense_search: false,
        enable_hybrid_search: true,
        hybrid_config: Some(HybridConfig {
            dense_k: 0,
            enable_sparse: true,
            enable_rerank: false,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn attach_mock_dense(
    store: &mut PersistentStore,
    embedder: Arc<dyn Embedder>,
    with_hybrid: bool,
) -> Arc<DenseSearcher> {
    let dense = Arc::new(DenseSearcher::with_embedder(
        embedder,
        DenseSearchConfig {
            persist: false,
            ..Default::default()
        },
    ));
    store.dense_searcher = Some(Arc::clone(&dense));
    if with_hybrid {
        let hybrid = HybridSearcher::new(
            Arc::clone(&dense),
            None,
            HybridConfig {
                enable_sparse: false,
                ..Default::default()
            },
        );
        store.hybrid_searcher = Some(Arc::new(hybrid));
    }
    dense
}

fn segment_payload_path(base_dir: &Path, tenant: &TenantId, segment_id: u64) -> PathBuf {
    base_dir
        .join("tenants")
        .join(tenant.as_str())
        .join("segments")
        .join(format!("seg_{segment_id:06}"))
        .join("payload.bin")
}

fn segment_index_path(base_dir: &Path, tenant: &TenantId, segment_id: u64) -> PathBuf {
    base_dir
        .join("tenants")
        .join(tenant.as_str())
        .join("segments")
        .join(format!("seg_{segment_id:06}"))
        .join("payload.idx")
}

fn corrupt_segment_payload(base_dir: &Path, tenant: &TenantId, segment_id: u64) {
    let payload_path = segment_payload_path(base_dir, tenant, segment_id);
    let mut bytes = fs::read(&payload_path).unwrap();
    assert!(!bytes.is_empty(), "payload file must not be empty");
    bytes[0] ^= 0xFF;
    fs::write(payload_path, bytes).unwrap();
}

struct SlowEmbedder {
    inner: MockEmbedder,
    delay: Duration,
}

#[async_trait::async_trait]
impl Embedder for SlowEmbedder {
    async fn embed_texts(&self, texts: &[&str]) -> Result<Vec<crate::embeddings::EmbeddingResult>> {
        tokio::time::sleep(self.delay).await;
        self.inner.embed_texts(texts).await
    }

    async fn embed_query(&self, query: &str) -> Result<crate::embeddings::EmbeddingResult> {
        self.inner.embed_query(query).await
    }

    fn dimension(&self) -> usize {
        self.inner.dimension()
    }

    fn config(&self) -> &crate::embeddings::EmbeddingConfig {
        self.inner.config()
    }
}

struct TextCountingEmbedder {
    inner: MockEmbedder,
    texts: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Embedder for TextCountingEmbedder {
    async fn embed_texts(&self, texts: &[&str]) -> Result<Vec<crate::embeddings::EmbeddingResult>> {
        self.texts.fetch_add(texts.len(), Ordering::SeqCst);
        self.inner.embed_texts(texts).await
    }

    async fn embed_query(&self, query: &str) -> Result<crate::embeddings::EmbeddingResult> {
        self.inner.embed_query(query).await
    }

    fn dimension(&self) -> usize {
        self.inner.dimension()
    }

    fn config(&self) -> &crate::embeddings::EmbeddingConfig {
        self.inner.config()
    }
}

fn unloadable_embedder() -> (Arc<crate::embeddings::CandleEmbedder>, Arc<AtomicUsize>) {
    let loads = Arc::new(AtomicUsize::new(0));
    let embedder = Arc::new(crate::embeddings::CandleEmbedder::unloadable_for_tests(
        MODEL_CAUSE,
        Arc::clone(&loads),
    ));
    (embedder, loads)
}

fn make_store_with_unloadable_model() -> (PersistentStore, tempfile::TempDir, Arc<AtomicUsize>) {
    let (mut store, dir) = make_test_store();
    embedding_revision::mark_current(dir.path()).unwrap();
    let (embedder, loads) = unloadable_embedder();
    let dense = Arc::new(
        DenseSearcher::with_embedder(
            embedder,
            DenseSearchConfig {
                persist: false,
                ..Default::default()
            },
        )
        .with_base_path(dir.path().to_path_buf()),
    );
    let sparse = Arc::new(Bm25Index::with_path(Some(dir.path().join("sparse_index"))).unwrap());
    let hybrid = HybridSearcher::new(
        dense.clone(),
        Some(sparse.clone()),
        HybridConfig {
            reranker: RerankerConfig {
                mode: RerankerMode::Feature,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    store.dense_searcher = Some(dense);
    store.sparse_index = Some(sparse);
    store.hybrid_searcher = Some(Arc::new(hybrid));
    (store, dir, loads)
}

async fn store_awaiting_embedding_rebuild(
    embedder: Arc<dyn Embedder>,
) -> (PersistentStore, tempfile::TempDir, TenantId) {
    let (mut store, dir) = make_test_store();
    let tenant = make_tenant();
    for text in [
        "alpha scheduler quota",
        "bravo wal replay",
        "charlie cache eviction",
    ] {
        Store::add(&store, make_chunk(&tenant, text)).await.unwrap();
    }
    store.dense_searcher = Some(Arc::new(
        DenseSearcher::with_embedder(embedder, DenseSearchConfig::default())
            .with_base_path(dir.path().to_path_buf()),
    ));
    fs::write(
        dir.path().join("embedding_revision"),
        format!("{} rebuilding\n", crate::embeddings::EMBEDDING_REVISION),
    )
    .unwrap();
    store
        .embedding_rebuild_pending
        .store(true, Ordering::Release);
    (store, dir, tenant)
}

async fn rebuild_with_working_embedder(
    dir: &tempfile::TempDir,
    tenant: &TenantId,
    chunks: &[(ChunkId, &str)],
) {
    let revision = crate::embeddings::EMBEDDING_REVISION;
    assert_eq!(
        embedding_revision_marker(dir.path()),
        format!("{revision} rebuilding"),
        "skipped writes must leave a durable rebuild request"
    );
    let pending = embedding_revision::prepare(dir.path()).unwrap();
    assert!(pending, "next writer must see a pending rebuild");

    let mut store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: false,
        backfill_hnsw_on_startup: false,
        ..Default::default()
    })
    .unwrap();
    let dense = Arc::new(
        DenseSearcher::with_embedder(Arc::new(MockEmbedder::new()), DenseSearchConfig::default())
            .with_base_path(dir.path().to_path_buf()),
    );
    store.dense_searcher = Some(Arc::clone(&dense));
    store
        .embedding_rebuild_pending
        .store(pending, Ordering::Release);

    let RepairSchedule::Scheduled(done) = store.schedule_hnsw_repair(RepairKind::Startup) else {
        panic!("the repair must be scheduled");
    };
    assert!(done.await.unwrap());
    assert!(!store.embedding_rebuild_pending.load(Ordering::Acquire));
    assert_eq!(embedding_revision_marker(dir.path()), revision.to_string());
    assert_eq!(dense.index_len(tenant), chunks.len());
    for (chunk_id, text) in chunks {
        let hits = dense.search(tenant, text, 1).await.unwrap();
        assert_eq!(
            hits.first().map(|h| &h.chunk_id),
            Some(chunk_id),
            "{text:?}"
        );
    }
}

#[tokio::test]
async fn ops_regression_dense_unavailable_uses_bm25_for_old_chunks() {
    let dir = tempdir().unwrap();
    let store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().into(),
        enable_dense_search: false,
        enable_hybrid_search: true,
        ..Default::default()
    })
    .unwrap();
    let tenant = TenantId::new("fallback_ops").unwrap();
    let wanted = store
        .add(MemoryChunk::new(
            tenant.clone(),
            "running sentinel pipeline",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    for i in 0..8 {
        store
            .add(MemoryChunk::new(
                tenant.clone(),
                format!("recent unrelated {i}"),
                ChunkType::Doc,
            ))
            .await
            .unwrap();
    }
    store.sparse_index().unwrap().commit().unwrap();
    let hits = store
        .search_with_scores(&tenant, "run pipeline", 1)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0.chunk_id, wanted);
    assert_ne!(store.retrieval_mode(), "text_fallback");
}

#[tokio::test]
async fn sparse_revision_rebuilds_punctuation_and_all_tenants_once_on_writer_open() {
    // 1. Revision 1 rebuilds punctuation analyzer tokens (`#873`) from payloads.
    let dir1 = tempdir().unwrap();
    let cfg1 = make_sparse_only_config(dir1.path().to_path_buf());
    let t1 = TenantId::new("revision_one").unwrap();
    let id1 = {
        let store = PersistentStore::open(cfg1.clone()).unwrap();
        let id = store
            .add(MemoryChunk::new(
                t1.clone(),
                "Fixed #873 in the parser.",
                ChunkType::Doc,
            ))
            .await
            .unwrap();
        let index = store.sparse_index().unwrap();
        index.delete(&t1, &id).unwrap();
        index.insert(&t1, &id, &["obsolete tokens".into()]).unwrap();
        index.commit().unwrap();
        id
    };
    fs::write(dir1.path().join("sparse_revision"), "1\n").unwrap();
    {
        let store = PersistentStore::open(cfg1).unwrap();
        let hits = store
            .sparse_index()
            .unwrap()
            .search(&t1, "873", 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk_id, id1);
        assert_eq!(
            fs::read_to_string(dir1.path().join("sparse_revision")).unwrap(),
            current_revision_marker()
        );
    }

    // 2. Revision 0 skips rebuild on read-only open, rebuilds all tenants once on writer open,
    //    and does not discard current-revision index on subsequent reopen.
    let dir2 = tempdir().unwrap();
    let cfg2 = make_sparse_only_config(dir2.path().to_path_buf());
    let tenants = [
        TenantId::new("revision_a").unwrap(),
        TenantId::new("revision_b").unwrap(),
    ];
    let mut ids = Vec::new();
    {
        let store = PersistentStore::open(cfg2.clone()).unwrap();
        for tenant in &tenants {
            ids.push(
                store
                    .add(MemoryChunk::new(
                        tenant.clone(),
                        "ERROR Running sentinel",
                        ChunkType::Doc,
                    ))
                    .await
                    .unwrap(),
            );
        }
    }
    {
        let index = Bm25Index::with_path(Some(dir2.path().join("sparse_index"))).unwrap();
        for (tenant, id) in tenants.iter().zip(&ids) {
            index.delete(tenant, id).unwrap();
            index
                .insert(tenant, id, &["obsolete tokens".into()])
                .unwrap();
        }
        index.commit().unwrap();
    }
    let marker = dir2.path().join("sparse_revision");
    fs::write(&marker, "0\n").unwrap();
    {
        let ro = PersistentStore::open(PersistentStoreConfig {
            read_only: true,
            ..cfg2.clone()
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&marker).unwrap(), "0\n");
        assert!(ro
            .sparse_index()
            .unwrap()
            .search(&tenants[0], "error", 10)
            .unwrap()
            .is_empty());
    }
    {
        let store = PersistentStore::open(cfg2.clone()).unwrap();
        for (tenant, id) in tenants.iter().zip(&ids) {
            let hits = store
                .sparse_index()
                .unwrap()
                .search(tenant, "error", 10)
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(&hits[0].chunk_id, id);
            assert!(store
                .sparse_index()
                .unwrap()
                .search(tenant, "obsolete", 10)
                .unwrap()
                .is_empty());
        }
        assert_eq!(
            fs::read_to_string(&marker).unwrap(),
            current_revision_marker()
        );
    }
    let extra = ChunkId::new();
    {
        let index = Bm25Index::with_path(Some(dir2.path().join("sparse_index"))).unwrap();
        index
            .insert(&tenants[0], &extra, &["keepcurrent".into()])
            .unwrap();
        index.commit().unwrap();
    }
    let store = PersistentStore::open(cfg2).unwrap();
    assert_eq!(
        store
            .sparse_index()
            .unwrap()
            .search(&tenants[0], "keepcurrent", 10)
            .unwrap()[0]
            .chunk_id,
        extra
    );
}

#[tokio::test]
async fn sparse_revision_skips_bad_payloads_without_rebuilding_healthy_tenants_again() {
    for damage in ["missing", "checksum"] {
        let dir = tempdir().unwrap();
        let config = make_sparse_only_config(dir.path().to_path_buf());
        let healthy = TenantId::new("healthy_sparse").unwrap();
        let broken = TenantId::new("broken_sparse").unwrap();
        let (healthy_id, broken_id) = {
            let store = PersistentStore::open(config.clone()).unwrap();
            let h = store
                .add(MemoryChunk::new(
                    healthy.clone(),
                    "ERROR sentinel",
                    ChunkType::Doc,
                ))
                .await
                .unwrap();
            let b = store
                .add(MemoryChunk::new(
                    broken,
                    "unreadable payload",
                    ChunkType::Doc,
                ))
                .await
                .unwrap();
            (h, b)
        };
        if damage == "missing" {
            let conn = Connection::open(dir.path().join("metadata.db")).unwrap();
            conn.execute(
                "UPDATE chunks SET ordinal = 999 WHERE chunk_id = ?1",
                [broken_id.to_string()],
            )
            .unwrap();
        } else {
            let payload = dir
                .path()
                .join("tenants/broken_sparse/segments/seg_000001/payload.bin");
            let mut bytes = fs::read(&payload).unwrap();
            bytes[0] ^= 1;
            fs::write(payload, bytes).unwrap();
        }
        fs::write(dir.path().join("tenants/broken_sparse/wal.log"), b"").unwrap();
        let marker = dir.path().join("sparse_revision");
        fs::write(&marker, "1 rebuilding\n").unwrap();
        for _ in 0..2 {
            let store = PersistentStore::open(config.clone()).unwrap();
            let hits = store
                .sparse_index()
                .unwrap()
                .search(&healthy, "error", 10)
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].chunk_id, healthy_id);
            assert_eq!(
                fs::read_to_string(&marker).unwrap(),
                current_revision_marker()
            );
            drop(store);
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test]
async fn sparse_only_store_search_corrupt_open_and_missing_read_only() {
    // 1. Searches without a dense index.
    let dir = tempdir().unwrap();
    let store = PersistentStore::open(make_sparse_only_config(dir.path().to_path_buf())).unwrap();
    assert!(store.dense_searcher.is_none());
    assert!(store.hybrid_searcher.is_some());
    let tenant = TenantId::new("sparse_only").unwrap();
    let id = store
        .add(MemoryChunk::new(
            tenant.clone(),
            "lexical zanzibar sentinel",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    let results = store.search(&tenant, "zanzibar", 10).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].chunk_id, id);

    // 2. Fails closed when sparse_index path is not a directory.
    let bad_dir = tempdir().unwrap();
    fs::write(bad_dir.path().join("sparse_index"), b"not a directory").unwrap();
    let err = match PersistentStore::open(make_sparse_only_config(bad_dir.path().to_path_buf())) {
        Ok(_) => panic!("invalid sparse index path must fail closed"),
        Err(err) => err,
    };
    assert!(err
        .to_string()
        .contains("sparse-only search requires a readable BM25 index"));

    // 3. Read-only open on missing data dir returns empty results and creates nothing.
    let missing_root = tempdir().unwrap();
    let missing_dir = missing_root.path().join("missing");
    let mut ro_cfg = make_sparse_only_config(missing_dir.clone());
    ro_cfg.read_only = true;
    let ro = PersistentStore::open(ro_cfg).unwrap();
    assert!(ro
        .search(
            &TenantId::new("missing_sparse_only").unwrap(),
            "anything",
            10
        )
        .await
        .unwrap()
        .is_empty());
    assert!(!missing_dir.exists());
}

#[tokio::test(flavor = "current_thread")]
async fn hybrid_search_debug_preview_handles_multibyte_query() {
    let (store, _dir) = make_test_store();
    let tenant = make_tenant();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    store
        .hybrid_search(&tenant, &"€".repeat(51), 1)
        .await
        .unwrap();
}

#[tokio::test]
async fn consolidation_candidate_visibility_and_cold_dense_refresh() {
    // 1. Promoted candidate is refreshed into a cold dense index.
    let (mut store, _dir) = make_test_store();
    let tenant = TenantId::new("refresh_promoted").unwrap();
    let candidate_id = store
        .add_consolidation_candidate(
            MemoryChunk::new(
                tenant.clone(),
                "promoted candidate dense refresh",
                ChunkType::Summary,
            )
            .with_status(ChunkStatus::Candidate),
        )
        .await
        .unwrap();
    let dense = attach_mock_dense(&mut store, Arc::new(MockEmbedder::new()), false);
    store
        .metadata
        .update_lifecycle(
            &tenant,
            &candidate_id,
            &LifecycleDelta {
                status: Some(ChunkStatus::Final),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!dense.contains_chunk(&tenant, &candidate_id));
    store
        .refresh_promoted_chunks(&tenant, std::slice::from_ref(&candidate_id))
        .await
        .unwrap();
    assert!(dense.contains_chunk(&tenant, &candidate_id));
    assert_eq!(
        store
            .get(&tenant, &candidate_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ChunkStatus::Final
    );

    // 2. Physically indexed Candidate is never returned by dense/hybrid search.
    let (mut store2, _dir2) = make_test_store();
    let dense2 = attach_mock_dense(&mut store2, Arc::new(MockEmbedder::new()), true);
    let t2 = TenantId::new("candidate_dense").unwrap();
    let visible_id = store2
        .add(MemoryChunk::new(
            t2.clone(),
            "dense candidate visibility control",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    let staged_id = store2
        .add_consolidation_candidate(
            MemoryChunk::new(
                t2.clone(),
                "dense candidate visibility staged",
                ChunkType::Summary,
            )
            .with_status(ChunkStatus::Candidate),
        )
        .await
        .unwrap();
    assert!(dense2.contains_chunk(&t2, &staged_id));
    let ids: Vec<ChunkId> = store2
        .search_with_scores(&t2, "dense candidate visibility", 10)
        .await
        .unwrap()
        .into_iter()
        .map(|(chunk, _)| chunk.chunk_id)
        .collect();
    assert!(ids.contains(&visible_id));
    assert!(!ids.contains(&staged_id));
}

#[test]
fn write_epoch_read_only_guard_and_config_defaults() {
    let default_cfg = PersistentStoreConfig::default();
    assert!(default_cfg.async_index_batch_size > 0);
    assert!(default_cfg.async_index_poll_ms > 0);

    for (initial, env_val, expected) in [
        (false, None, true),
        (false, Some("0"), false),
        (true, Some("1"), true),
    ] {
        let mut cfg = PersistentStoreConfig {
            enable_async_indexing: initial,
            ..Default::default()
        };
        cfg.apply_warm_worker_availability_defaults(env_val);
        assert_eq!(cfg.enable_async_indexing, expected);
    }

    // Writable store bumps write_epoch on each ensure_writable.
    let (store, dir) = make_test_store();
    let b0 = store.write_epoch.load(Ordering::Acquire);
    store.ensure_writable("test_write").unwrap();
    let b1 = store.write_epoch.load(Ordering::Acquire);
    store.ensure_writable("test_write").unwrap();
    let b2 = store.write_epoch.load(Ordering::Acquire);
    assert!(b1 > b0 && b2 > b1);
    drop(store);

    // Read-only store rejects ensure_writable without bumping write_epoch.
    let ro = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        read_only: true,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    })
    .unwrap();
    let before = ro.write_epoch.load(Ordering::Acquire);
    assert!(matches!(
        ro.ensure_writable("test_write").unwrap_err(),
        MemdError::ReadOnlyStore { .. }
    ));
    assert_eq!(ro.write_epoch.load(Ordering::Acquire), before);
}

#[tokio::test]
async fn ryw_probe_own_writes_external_write_wal_baseline_and_read_only() {
    // 1. Own writes report OwnWrites then Clean; external SQLite write reports External { repaired: true }.
    let (store, dir) = make_test_store();
    let tenant = make_tenant();
    assert_eq!(
        store.probe_external_mutation().await,
        ExternalMutationOutcome::Clean
    );
    store
        .add(make_chunk(&tenant, "probe own write"))
        .await
        .unwrap();
    assert_eq!(
        store.probe_external_mutation().await,
        ExternalMutationOutcome::OwnWrites
    );
    assert_eq!(
        store.probe_external_mutation().await,
        ExternalMutationOutcome::Clean
    );
    let stats = store.ryw_probe_stats().unwrap();
    assert_eq!(
        (stats.checks, stats.external_detected, stats.repairs),
        (3, 0, 0)
    );

    let conn = Connection::open(dir.path().join("metadata.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS ryw_probe_external_test(x INTEGER)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO ryw_probe_external_test(x) VALUES (1)", [])
        .unwrap();
    drop(conn);
    assert_eq!(
        store.probe_external_mutation().await,
        ExternalMutationOutcome::External { repaired: true }
    );
    let stats = store.ryw_probe_stats().unwrap();
    assert_eq!(
        (stats.checks, stats.external_detected, stats.repairs),
        (4, 1, 1)
    );
    assert!(!stats.repair_in_progress);
    drop(store);

    // 2. Read-only store reports Unavailable and no probe stats.
    let ro = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        read_only: true,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        ro.probe_external_mutation().await,
        ExternalMutationOutcome::Unavailable
    );
    assert_eq!(ro.ryw_probe_stats(), None);

    // 3. Startup WAL recovery sets probe baseline to Clean.
    let wal_dir = tempdir().unwrap();
    let wal_cfg = || PersistentStoreConfig {
        data_dir: wal_dir.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 0,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    };
    {
        let s = PersistentStore::open(wal_cfg()).unwrap();
        s.add(make_chunk(&tenant, "chunk recovered before probe baseline"))
            .await
            .unwrap();
    }
    let reopened = PersistentStore::open(wal_cfg()).unwrap();
    assert_eq!(
        reopened.probe_external_mutation().await,
        ExternalMutationOutcome::Clean
    );
    let s = reopened.ryw_probe_stats().unwrap();
    assert_eq!((s.checks, s.external_detected, s.repairs), (1, 0, 0));
}

#[tokio::test]
async fn hnsw_repair_single_flight_inflight_probe_and_bookkeeping() {
    // 1. State machine: Probe re-arms pending, Startup does not.
    let state = HnswRepairState::default();
    assert!(state.try_begin_or_arm(RepairKind::Probe));
    assert!(state.repair_in_progress());
    assert!(!state.try_begin_or_arm(RepairKind::Probe));
    assert!(state.finish_or_continue());
    assert!(state.repair_in_progress());
    assert!(!state.finish_or_continue());
    assert!(!state.repair_in_progress());

    assert!(state.try_begin_or_arm(RepairKind::Probe));
    assert!(!state.try_begin_or_arm(RepairKind::Startup));
    assert!(!state.finish_or_continue());
    assert!(!state.repair_in_progress());

    // 2. Single-flight scheduling resets cleanly after completion.
    let (store, dir) = make_test_store();
    let first = store.schedule_hnsw_repair(RepairKind::Probe);
    let second = store.schedule_hnsw_repair(RepairKind::Probe);
    assert!(matches!(first, RepairSchedule::Scheduled(_)));
    assert!(matches!(second, RepairSchedule::AlreadyInFlight));
    if let RepairSchedule::Scheduled(rx) = first {
        assert!(matches!(rx.await, Ok(true)));
    }
    assert!(!store.repair_state.repair_in_progress());

    // 3. External mutation while repair is already in flight returns repaired=false without blocking.
    let _held = store.schedule_hnsw_repair(RepairKind::Probe);
    assert!(store.repair_state.repair_in_progress());
    let conn = Connection::open(dir.path().join("metadata.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS ryw_probe_inflight_test(x INTEGER)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO ryw_probe_inflight_test(x) VALUES (1)", [])
        .unwrap();
    drop(conn);
    assert_eq!(
        store.probe_external_mutation().await,
        ExternalMutationOutcome::External { repaired: false }
    );
    assert!(store.ryw_probe_stats().unwrap().repair_in_progress);
}

#[tokio::test]
async fn crud_soft_delete_long_split_and_tenant_isolation() {
    let (store, _dir) = make_test_store();
    let tenant_a = TenantId::new("tenant_a").unwrap();
    let tenant_b = TenantId::new("tenant_b").unwrap();

    // Add, get, and sync index_state.
    let id1 = store
        .add(make_chunk(&tenant_a, "hello persistent secret"))
        .await
        .unwrap();
    assert_eq!(
        store.get(&tenant_a, &id1).await.unwrap().unwrap().text,
        "hello persistent secret"
    );
    assert_eq!(
        store.metadata.count_by_index_state(&tenant_a).unwrap(),
        (0, 1, 0)
    );

    // Tenant isolation on get and search.
    assert!(store.get(&tenant_b, &id1).await.unwrap().is_none());
    assert!(store
        .search(&tenant_b, "secret", 10)
        .await
        .unwrap()
        .is_empty());

    // Soft delete hides chunk from get and search, tracked by stats.
    let id2 = store
        .add(make_chunk(&tenant_a, "to delete marker"))
        .await
        .unwrap();
    assert!(store.delete(&tenant_a, &id2).await.unwrap());
    assert!(store.get(&tenant_a, &id2).await.unwrap().is_none());
    assert!(store
        .search(&tenant_a, "delete marker", 10)
        .await
        .unwrap()
        .is_empty());
    let stats = store.stats(&tenant_a).await.unwrap();
    assert_eq!((stats.total_chunks, stats.deleted_chunks), (2, 1));

    // Long document splits into multiple chunks.
    let long_tenant = TenantId::new("long_tenant").unwrap();
    store
        .add(make_chunk(&long_tenant, &make_long_document()))
        .await
        .unwrap();
    assert!(store.stats(&long_tenant).await.unwrap().total_chunks > 1);
}

#[tokio::test]
async fn stats_counts_chunk_types_without_list_cap() {
    let (store, _dir) = make_test_store();
    let tenant = make_tenant();
    let rows: Vec<_> = (0..10_050usize)
        .map(|i| ChunkMetadata {
            chunk_id: ChunkId::new(),
            tenant_id: tenant.clone(),
            project_id: None,
            segment_id: i as u64,
            ordinal: 0,
            chunk_type: if i % 2 == 0 {
                ChunkType::Doc
            } else {
                ChunkType::Summary
            },
            status: if i < 5 {
                ChunkStatus::Deleted
            } else {
                ChunkStatus::Final
            },
            timestamp_created: i as i64,
            hash: format!("hash-{i}"),
            source_uri: None,
            lifecycle: crate::types::LifecycleMetadata::default(),
            canonical_text: Some(format!("stats row {i}")),
            ingestion_mode: crate::types::IngestionMode::Document,
        })
        .collect();
    store.metadata.insert_many(&rows).unwrap();

    let stats = store.stats(&tenant).await.unwrap();
    assert_eq!(stats.total_chunks, 10_050);
    assert_eq!(stats.deleted_chunks, 5);
    assert_eq!(stats.active_chunks, 10_045);
    assert_eq!(
        stats.chunk_types_all.values().sum::<usize>(),
        stats.total_chunks
    );
    assert_eq!(
        stats.chunk_types_active.values().sum::<usize>(),
        stats.active_chunks
    );
    assert_eq!(
        stats.chunk_types_deleted.values().sum::<usize>(),
        stats.deleted_chunks
    );
    assert_eq!(stats.chunk_types, stats.chunk_types_active);
}

#[tokio::test]
async fn async_indexing_scaffold_settle_and_pending_sweep_recovery() {
    let dir = tempdir().unwrap();
    let tenant = make_tenant();
    let store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: true,
        hybrid_config: Some(HybridConfig {
            dense_k: 0,
            ..Default::default()
        }),
        enable_async_indexing: true,
        async_index_poll_ms: 25,
        ..Default::default()
    })
    .unwrap();
    assert!(store.async_indexing_enabled());

    let chunk_id = store
        .add(make_chunk(&tenant, "sweep pending recovery"))
        .await
        .unwrap();

    let mut saw_indexed = false;
    for _ in 0..20 {
        let (_, indexed, failed) = store.metadata.count_by_index_state(&tenant).unwrap();
        assert_eq!(failed, 0);
        if indexed > 0 {
            saw_indexed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_indexed,
        "async worker must eventually mark chunk indexed"
    );

    // Re-marking as pending triggers background sweep re-indexing.
    store
        .metadata
        .mark_index_pending(&tenant, std::slice::from_ref(&chunk_id), current_time_ms())
        .unwrap();
    let mut recovered = false;
    for _ in 0..25 {
        let (pending, indexed, failed) = store.metadata.count_by_index_state(&tenant).unwrap();
        assert_eq!(failed, 0);
        if pending == 0 && indexed > 0 {
            recovered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(recovered, "worker sweep must re-index pending chunks");
    let hits = store
        .sparse_index()
        .unwrap()
        .search(&tenant, "sweep", 10)
        .unwrap();
    assert!(hits.iter().any(|hit| hit.chunk_id == chunk_id));
}

#[tokio::test]
async fn get_chunk_recovers_when_segments_cache_loses_entry() {
    let dir = tempdir().unwrap();
    let store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        segment_max_chunks: 1,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    })
    .unwrap();
    let tenant = make_tenant();

    let finalized_id = store
        .add(make_chunk(
            &tenant,
            "finalized bytes that must survive cache drift",
        ))
        .await
        .unwrap();
    let _ = store
        .add(make_chunk(&tenant, "subsequent chunk forces rollover"))
        .await
        .unwrap();

    let meta = store.metadata.get(&tenant, &finalized_id).unwrap().unwrap();
    let tenant_store = store.tenants.read().get(tenant.as_str()).cloned().unwrap();
    assert!(tenant_store
        .segments
        .write()
        .remove(&meta.segment_id)
        .is_some());

    assert!(store.get(&tenant, &finalized_id).await.unwrap().is_some());
    assert!(tenant_store.segments.read().contains_key(&meta.segment_id));
}

#[tokio::test]
async fn text_and_hybrid_search_skip_crc_corrupted_active_and_finalized_chunks() {
    let tenant = make_tenant();

    // 1. Text search skips CRC-corrupted active chunk and finalized chunk.
    for corrupt_finalized in [false, true] {
        let dir = tempdir().unwrap();
        let store = PersistentStore::open(PersistentStoreConfig {
            data_dir: dir.path().to_path_buf(),
            segment_max_chunks: 1,
            wal_checkpoint_interval: 10,
            enable_dense_search: false,
            enable_hybrid_search: false,
            ..Default::default()
        })
        .unwrap();
        let first_id = store
            .add(make_chunk(&tenant, "first search chunk"))
            .await
            .unwrap();
        let second_id = store
            .add(make_chunk(&tenant, "second search chunk"))
            .await
            .unwrap();
        let (corrupted_id, healthy_id) = if corrupt_finalized {
            (first_id, second_id)
        } else {
            assert!(store.get(&tenant, &second_id).await.unwrap().is_some());
            (second_id, first_id)
        };
        let seg = store
            .metadata
            .get(&tenant, &corrupted_id)
            .unwrap()
            .unwrap()
            .segment_id;
        corrupt_segment_payload(dir.path(), &tenant, seg);

        let ids: Vec<ChunkId> = store
            .search(&tenant, "chunk", 10)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.chunk_id)
            .collect();
        assert!(
            ids.contains(&healthy_id),
            "corrupt_finalized={corrupt_finalized}"
        );
        assert!(
            !ids.contains(&corrupted_id),
            "corrupt_finalized={corrupt_finalized}"
        );
    }

    // 2. Hybrid search skips CRC-corrupted active chunk.
    let dir = tempdir().unwrap();
    let mut store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        segment_max_chunks: 1,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    })
    .unwrap();
    let dense = Arc::new(DenseSearcher::with_embedder(
        Arc::new(MockEmbedder::new()),
        DenseSearchConfig {
            persist: false,
            ..Default::default()
        },
    ));
    store.hybrid_searcher = Some(Arc::new(HybridSearcher::new(
        dense,
        None,
        HybridConfig {
            enable_sparse: false,
            reranker: RerankerConfig {
                mode: RerankerMode::Feature,
                ..Default::default()
            },
            ..Default::default()
        },
    )));
    let healthy_id = store
        .add(make_chunk(&tenant, "healthy hybrid retrieval chunk"))
        .await
        .unwrap();
    let corrupted_id = store
        .add(make_chunk(&tenant, "corrupted hybrid retrieval chunk"))
        .await
        .unwrap();
    assert!(store.get(&tenant, &corrupted_id).await.unwrap().is_some());
    let seg = store
        .metadata
        .get(&tenant, &corrupted_id)
        .unwrap()
        .unwrap()
        .segment_id;
    corrupt_segment_payload(dir.path(), &tenant, seg);

    let ids: Vec<ChunkId> = store
        .search(&tenant, "retrieval", 10)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.chunk_id)
        .collect();
    assert!(ids.contains(&healthy_id));
    assert!(!ids.contains(&corrupted_id));
}

#[tokio::test]
async fn list_chunks_skips_unreadable_segment_and_filters_project_metadata_first() {
    let tenant = make_tenant();

    // 1. list_chunks skips finalized segment whose payload.idx was removed.
    let dir1 = tempdir().unwrap();
    let cfg1 = PersistentStoreConfig {
        data_dir: dir1.path().to_path_buf(),
        segment_max_chunks: 1,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    };
    let (unreadable_id, healthy_id, unreadable_seg) = {
        let s = PersistentStore::open(cfg1.clone()).unwrap();
        let u = s
            .add(make_chunk(&tenant, "unreadable context chunk"))
            .await
            .unwrap();
        let h = s
            .add(make_chunk(&tenant, "healthy context chunk"))
            .await
            .unwrap();
        let seg = s.metadata.get(&tenant, &u).unwrap().unwrap().segment_id;
        (u, h, seg)
    };
    fs::remove_file(segment_index_path(dir1.path(), &tenant, unreadable_seg)).unwrap();
    fs::write(
        dir1.path()
            .join("tenants")
            .join(tenant.as_str())
            .join("wal.log"),
        [],
    )
    .unwrap();
    let s1 = PersistentStore::open(cfg1).unwrap();
    let ids: Vec<ChunkId> = s1
        .list_chunks(&tenant, 10, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.chunk_id)
        .collect();
    assert!(ids.contains(&healthy_id));
    assert!(!ids.contains(&unreadable_id));

    // 2. list_chunks_for_project filters metadata before touching unrelated project's broken segment.
    let dir2 = tempdir().unwrap();
    let cfg2 = PersistentStoreConfig {
        data_dir: dir2.path().to_path_buf(),
        segment_max_chunks: 1,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    };
    let (wanted_id, unrelated_seg) = {
        let s = PersistentStore::open(cfg2.clone()).unwrap();
        let w = s
            .add(
                make_chunk(&tenant, "wanted project context")
                    .with_project(ProjectId::new(Some("wanted"))),
            )
            .await
            .unwrap();
        std::thread::sleep(Duration::from_millis(2));
        let u = s
            .add(
                make_chunk(&tenant, "newer unrelated context")
                    .with_project(ProjectId::new(Some("other"))),
            )
            .await
            .unwrap();
        let seg = s.metadata.get(&tenant, &u).unwrap().unwrap().segment_id;
        (w, seg)
    };
    fs::remove_file(segment_index_path(dir2.path(), &tenant, unrelated_seg)).unwrap();
    let s2 = PersistentStore::open(cfg2).unwrap();
    let chunks = s2
        .list_chunks_for_project(&tenant, Some("wanted"), 1, 0)
        .await
        .unwrap();
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].chunk_id, wanted_id);
}

#[tokio::test]
async fn persistence_wal_recovery_and_finalize_before_truncate() {
    let tenant = make_tenant();

    // 1. Clean drop restart (wal_checkpoint_interval=0) and crash/WAL recovery (interval=10).
    for (wal_interval, text) in [(0, "persistent data"), (10, "crash test data")] {
        let dir = tempdir().unwrap();
        let chunk_id = {
            let store = PersistentStore::open(PersistentStoreConfig {
                data_dir: dir.path().to_path_buf(),
                segment_max_chunks: 100,
                wal_checkpoint_interval: wal_interval,
                enable_dense_search: false,
                enable_hybrid_search: false,
                ..Default::default()
            })
            .unwrap();
            store.add(make_chunk(&tenant, text)).await.unwrap()
        };
        let reopened = PersistentStore::open(PersistentStoreConfig {
            data_dir: dir.path().to_path_buf(),
            segment_max_chunks: 100,
            wal_checkpoint_interval: 0,
            enable_dense_search: false,
            enable_hybrid_search: false,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            reopened
                .get(&tenant, &chunk_id)
                .await
                .unwrap()
                .unwrap()
                .text,
            text
        );
    }

    // 2. Explicit shutdown finalizes active segment before WAL truncate so reopen reads it.
    let dir = tempdir().unwrap();
    let cfg = || PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 0,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    };
    let sentinel_id = {
        let store = PersistentStore::open(cfg()).unwrap();
        let id = Store::add(&store, make_chunk(&tenant, "durability sentinel"))
            .await
            .unwrap();
        store.shutdown().unwrap();
        id
    };
    let reopened = PersistentStore::open(cfg()).unwrap();
    assert_eq!(
        Store::get(&reopened, &tenant, &sentinel_id)
            .await
            .unwrap()
            .unwrap()
            .text,
        "durability sentinel"
    );
}

#[tokio::test]
async fn wal_recovery_rebuilds_task_side_tables_with_and_without_projections() {
    let tenant = make_tenant();

    // 1. Artifact with projections: wipe all task side tables, reopen, verify full recovery.
    let dir1 = tempdir().unwrap();
    let cfg1 = || PersistentStoreConfig {
        data_dir: dir1.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 0,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    };
    let mut artifact = TaskArtifact::new_task_start(tenant.clone());
    artifact.project_id = ProjectId::new(Some("project_alpha".to_string()));
    artifact.goal = Some("Map the perturbation-responsive genes".to_string());
    artifact.dataset_refs = vec![crate::task_memory::DatasetRef {
        name: "rna_seq".to_string(),
        version: Some("v1".to_string()),
        description: None,
    }];
    let (task_id, artifact_id) = (artifact.task_id.clone(), artifact.artifact_id.clone());
    {
        let store = PersistentStore::open(cfg1()).unwrap();
        store
            .add_task_artifact(artifact.clone(), build_task_projections(&artifact))
            .await
            .unwrap();
        let conn = Connection::open(dir1.path().join("metadata.db")).unwrap();
        for table in [
            "artifact_links",
            "task_datasets",
            "task_entities",
            "task_events",
            "tasks",
            "task_artifacts",
        ] {
            conn.execute(&format!("DELETE FROM {table}"), []).unwrap();
        }
    }
    {
        let store = PersistentStore::open(cfg1()).unwrap();
        assert!(store
            .get_task_artifact(&tenant, &artifact_id)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            store
                .list_task_artifacts(&tenant, &task_id)
                .await
                .unwrap()
                .len(),
            1
        );
        let proj = store
            .search_task_projection_chunk_ids(
                &tenant,
                &TaskSearchFilters {
                    task_id: Some(task_id),
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
        assert!(!proj.is_empty());
    }

    // 2. Artifact without projections is stored and recovered cleanly.
    let dir2 = tempdir().unwrap();
    let cfg2 = || PersistentStoreConfig {
        data_dir: dir2.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 0,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    };
    let bare = TaskArtifact::new_task_start(tenant.clone());
    let (bare_task, bare_id) = (bare.task_id.clone(), bare.artifact_id.clone());
    {
        let store = PersistentStore::open(cfg2()).unwrap();
        let written = store.add_task_artifact(bare, Vec::new()).await.unwrap();
        assert!(written.projection_chunk_ids.is_empty());
        assert!(store
            .get_task_artifact(&tenant, &bare_id)
            .await
            .unwrap()
            .is_some());
        let conn = Connection::open(dir2.path().join("metadata.db")).unwrap();
        conn.execute("DELETE FROM tasks", []).unwrap();
        conn.execute("DELETE FROM task_artifacts", []).unwrap();
    }
    let store2 = PersistentStore::open(cfg2()).unwrap();
    assert!(store2
        .get_task_artifact(&tenant, &bare_id)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        store2
            .list_task_artifacts(&tenant, &bare_task)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(store2
        .search_task_projection_chunk_ids(&tenant, &TaskSearchFilters::default(), 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn next_segment_id_skips_over_orphan_directories() {
    let (store, temp) = make_test_store();
    let tenant = make_tenant();

    Store::add(&store, make_chunk(&tenant, "seed chunk"))
        .await
        .unwrap();
    let tenant_arc = store.get_or_create_tenant(tenant.as_str()).unwrap();
    let orphan_id = tenant_arc.next_segment_id() + 5;
    let orphan_dir = temp
        .path()
        .join("tenants")
        .join(tenant.as_str())
        .join("segments")
        .join(format!("seg_{orphan_id:06}"));
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::write(orphan_dir.join("payload.bin"), b"crashed mid-write").unwrap();

    assert!(tenant_arc.next_segment_id() > orphan_id);
}

#[tokio::test]
async fn rerank_and_feedback_scoring_in_persistent_store() {
    // 1. Hybrid reranker ranks recency deterministically for fixed/replayed/later timestamps.
    let (mut store, _dir) = make_test_store();
    let tenant = make_tenant();
    let now_ms = current_time_ms();
    let mut older = make_chunk(&tenant, "alpha beta exact lexical match");
    older.timestamp_created = now_ms - 30 * 24 * 60 * 60 * 1000;
    let older_id = store.add(older).await.unwrap();
    let mut newer = make_chunk(&tenant, "alpha parameter note");
    newer.timestamp_created = now_ms;
    let newer_id = store.add(newer).await.unwrap();

    let dense = Arc::new(DenseSearcher::with_embedder(
        Arc::new(MockEmbedder::new()),
        DenseSearchConfig {
            persist: false,
            ..Default::default()
        },
    ));
    store.hybrid_searcher = Some(Arc::new(HybridSearcher::new(
        dense,
        None,
        HybridConfig {
            enable_sparse: false,
            reranker: RerankerConfig {
                mode: RerankerMode::Feature,
                rrf_weight: 0.0,
                recency_weight: 1.0,
                recency_half_life_days: 7.0,
                project_weight: 0.0,
                type_weight: 0.0,
                query_text_weight: 0.0,
                cross_encoder_weight: 0.0,
            },
            ..Default::default()
        },
    )));

    let ranked = store
        .rerank_chunks_for_query(&tenant, "alpha beta", &[older_id, newer_id.clone()], 2)
        .await
        .unwrap();
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].0.chunk_id, newer_id);

    let cids: Vec<ChunkId> = ranked.iter().map(|(c, _)| c.chunk_id.clone()).collect();
    let fixed = Store::rerank_chunks_for_query_at(&store, &tenant, "alpha beta", &cids, 2, now_ms)
        .await
        .unwrap();
    let replay = Store::rerank_chunks_for_query_at(&store, &tenant, "alpha beta", &cids, 2, now_ms)
        .await
        .unwrap();
    let later = Store::rerank_chunks_for_query_at(
        &store,
        &tenant,
        "alpha beta",
        &cids,
        2,
        now_ms + 365 * 24 * 60 * 60 * 1000,
    )
    .await
    .unwrap();
    let bits = |rows: &[(MemoryChunk, f32)]| -> Vec<(ChunkId, u32)> {
        rows.iter()
            .map(|(c, s)| (c.chunk_id.clone(), s.to_bits()))
            .collect()
    };
    assert_eq!(bits(&fixed), bits(&replay));
    assert_ne!(bits(&fixed), bits(&later));

    // 2. Explicit relevance feedback adjusts search ranking.
    let (fb_store, _fb_dir) = make_test_store();
    let fb_old = fb_store
        .add(make_chunk(&tenant, "alpha retrieval note"))
        .await
        .unwrap();
    let fb_new = fb_store
        .add(make_chunk(&tenant, "beta retrieval note"))
        .await
        .unwrap();
    for (id, label) in [
        (&fb_old, crate::store::RelevanceLabel::Relevant),
        (&fb_old, crate::store::RelevanceLabel::Relevant),
        (&fb_new, crate::store::RelevanceLabel::Irrelevant),
        (&fb_new, crate::store::RelevanceLabel::Irrelevant),
    ] {
        fb_store
            .add_feedback(FeedbackEntry::new(
                tenant.clone(),
                "retrieval note",
                id.clone(),
                label,
                now_ms,
            ))
            .await
            .unwrap();
    }
    let fb_ranked = fb_store
        .search_with_scores(&tenant, "retrieval note", 10)
        .await
        .unwrap();
    assert_eq!(fb_ranked.len(), 2);
    assert_eq!(fb_ranked[0].0.chunk_id, fb_old);
}

#[tokio::test]
async fn backfill_hnsw_reindexes_cold_tenants_and_skips_warm_or_disabled() {
    // 1. Disabled dense search is a noop.
    let (disabled, _d0) = make_test_store();
    let noop = disabled.backfill_hnsw_for_cold_tenants().await.unwrap();
    assert_eq!((noop.tenants_backfilled, noop.chunks_indexed), (0, 0));

    // 2. Warm tenant is skipped; cold-swapped dense searcher is backfilled and searchable.
    let (mut store, _dir) = make_test_store();
    let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new());
    let warm_dense = attach_mock_dense(&mut store, Arc::clone(&embedder), true);
    let tenant = make_tenant();
    let texts = [
        "alpha lifecycle overlay prototype",
        "bravo wal recovery idempotent replay",
        "charlie lifecycle update",
    ];
    for text in texts {
        Store::add(&store, make_chunk(&tenant, text)).await.unwrap();
    }
    assert_eq!(warm_dense.index_len(&tenant), texts.len());

    let warm_stats = store.backfill_hnsw_for_cold_tenants().await.unwrap();
    assert_eq!(
        (warm_stats.tenants_backfilled, warm_stats.chunks_indexed),
        (0, 0)
    );

    let cold_dense = attach_mock_dense(&mut store, Arc::clone(&embedder), true);
    assert_eq!(cold_dense.index_len(&tenant), 0);
    let stats = store.backfill_hnsw_for_cold_tenants().await.unwrap();
    assert_eq!(stats.tenants_backfilled, 1);
    assert!(stats.chunks_indexed >= texts.len());
    assert_eq!(cold_dense.index_len(&tenant), texts.len());
    assert!(!store
        .search_with_scores(&tenant, "lifecycle", 10)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn backfill_hnsw_detects_staleness_via_per_chunk_membership_not_counts() {
    let (mut store, _dir) = make_test_store();
    let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new());
    attach_mock_dense(&mut store, Arc::clone(&embedder), true);
    let tenant = make_tenant();

    let id1 = Store::add(&store, make_chunk(&tenant, "first old chunk"))
        .await
        .unwrap();
    let id2 = Store::add(&store, make_chunk(&tenant, "second old chunk"))
        .await
        .unwrap();
    let _id3 = Store::add(&store, make_chunk(&tenant, "third old chunk"))
        .await
        .unwrap();
    assert!(store.delete(&tenant, &id1).await.unwrap());
    assert!(store.delete(&tenant, &id2).await.unwrap());

    let cold_dense = attach_mock_dense(&mut store, Arc::clone(&embedder), true);
    let id4 = Store::add(&store, make_chunk(&tenant, "new post-restart chunk"))
        .await
        .unwrap();
    assert_eq!(cold_dense.index_len(&tenant), 1);
    assert!(cold_dense.contains_chunk(&tenant, &id4));

    let stats = store.backfill_hnsw_for_cold_tenants().await.unwrap();
    assert_eq!((stats.tenants_backfilled, stats.chunks_indexed), (1, 1));
}

#[tokio::test]
async fn chunks_missing_embeddings_is_cache_aware() {
    let (mut store, _dir) = make_test_store();
    let dense = attach_mock_dense(&mut store, Arc::new(MockEmbedder::new()), false);
    let tenant = make_tenant();
    let id1 = Store::add(&store, make_chunk(&tenant, "indexed one"))
        .await
        .unwrap();
    let id2 = Store::add(&store, make_chunk(&tenant, "indexed two"))
        .await
        .unwrap();

    assert!(dense
        .chunks_missing_embeddings(&tenant, &[id1.clone(), id2])
        .is_empty());
    let ghost = ChunkId::new();
    assert_eq!(
        dense.chunks_missing_embeddings(&tenant, &[id1.clone(), ghost.clone()]),
        vec![ghost]
    );
    let other = TenantId::new("other_tenant").unwrap();
    assert_eq!(
        dense.chunks_missing_embeddings(&other, std::slice::from_ref(&id1)),
        vec![id1]
    );
}

#[tokio::test]
async fn sparse_backfill_rebuilds_empty_index_for_active_tenant() {
    let (mut store, dir) = make_test_store();
    let tenant = make_tenant();
    for text in [
        "the zanzibar expedition left in june",
        "unrelated second memory about compilers",
        "a third note mentioning harbor logistics",
    ] {
        store.add(make_chunk(&tenant, text)).await.unwrap();
    }

    let sparse = Arc::new(Bm25Index::with_path(Some(dir.path().join("sparse_index"))).unwrap());
    let dense = Arc::new(DenseSearcher::with_embedder(
        Arc::new(MockEmbedder::new()),
        DenseSearchConfig {
            persist: false,
            ..Default::default()
        },
    ));
    store.dense_searcher = Some(dense.clone());
    store.hybrid_searcher = Some(Arc::new(HybridSearcher::new(
        dense,
        Some(sparse.clone()),
        HybridConfig {
            reranker: RerankerConfig {
                mode: RerankerMode::Feature,
                ..Default::default()
            },
            ..Default::default()
        },
    )));

    assert_eq!(sparse.doc_count(&tenant).unwrap(), 0);
    assert!(store.any_tenant_sparse_cold());
    let stats = store.backfill_hnsw_for_cold_tenants().await.unwrap();
    assert_eq!(stats.chunks_indexed, 3);
    assert_eq!(sparse.doc_count(&tenant).unwrap(), 3);
    assert!(!store.any_tenant_sparse_cold());
    assert!(!sparse.search(&tenant, "zanzibar", 5).unwrap().is_empty());
}

#[tokio::test]
async fn repair_finishes_a_pending_embedding_rebuild() {
    let (store, dir, tenant) =
        store_awaiting_embedding_rebuild(Arc::new(MockEmbedder::new())).await;
    let RepairSchedule::Scheduled(done) = store.schedule_hnsw_repair(RepairKind::Startup) else {
        panic!("the repair must be scheduled");
    };
    assert!(done.await.unwrap());
    assert!(!store.embedding_rebuild_pending.load(Ordering::Acquire));
    assert_eq!(
        embedding_revision_marker(dir.path()),
        crate::embeddings::EMBEDDING_REVISION.to_string()
    );
    assert_eq!(store.dense_searcher.as_ref().unwrap().index_len(&tenant), 3);
    let index_dir = dir
        .path()
        .join("tenants")
        .join(tenant.to_string())
        .join("warm_index");
    assert!(fs::read_dir(&index_dir)
        .map(|mut e| e.next().is_some())
        .unwrap_or(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_lets_a_pending_embedding_rebuild_finish() {
    let embedder = Arc::new(SlowEmbedder {
        inner: MockEmbedder::new(),
        delay: Duration::from_millis(300),
    });
    let (store, dir, _tenant) = store_awaiting_embedding_rebuild(embedder).await;
    let RepairSchedule::Scheduled(_done) = store.schedule_hnsw_repair(RepairKind::Startup) else {
        panic!("the repair must be scheduled");
    };
    store.shutdown().unwrap();
    assert_eq!(
        embedding_revision_marker(dir.path()),
        crate::embeddings::EMBEDDING_REVISION.to_string()
    );
    assert!(!store.embedding_rebuild_pending.load(Ordering::Acquire));
}

#[tokio::test]
async fn open_and_read_commands_do_not_load_the_embedding_model() {
    let dir = tempdir().unwrap();
    let tenant = TenantId::new("cold_open").unwrap();
    let writer_config = PersistentStoreConfig {
        data_dir: dir.path().into(),
        enable_dense_search: false,
        enable_hybrid_search: false,
        enable_async_indexing: false,
        backfill_hnsw_on_startup: false,
        ..Default::default()
    };
    let chunk_id = {
        let store = PersistentStore::open(writer_config.clone()).unwrap();
        store
            .add(MemoryChunk::new(
                tenant.clone(),
                "cold open note",
                ChunkType::Doc,
            ))
            .await
            .unwrap()
    };

    let store = PersistentStore::open(PersistentStoreConfig {
        enable_dense_search: true,
        ..writer_config
    })
    .unwrap();
    let dense = store.dense_searcher.clone().expect("dense search enabled");
    assert_eq!(dense.dimension(), 384);
    assert!(!dense.embedder_loaded());
    assert_eq!(
        store.get(&tenant, &chunk_id).await.unwrap().unwrap().text,
        "cold open note"
    );
    assert_eq!(store.stats(&tenant).await.unwrap().active_chunks, 1);
    assert!(!dense.embedder_loaded());
}

#[tokio::test]
async fn shutdown_returns_a_failed_dense_save_after_finishing_the_rest() {
    let (mut store, dir) = make_test_store();
    let tenant = make_tenant();
    store.dense_searcher = Some(Arc::new(
        DenseSearcher::with_embedder(Arc::new(MockEmbedder::new()), DenseSearchConfig::default())
            .with_base_path(dir.path().to_path_buf()),
    ));
    Store::add(&store, make_chunk(&tenant, "alpha scheduler quota"))
        .await
        .unwrap();

    let tenant_dir = dir.path().join("tenants").join(tenant.to_string());
    fs::write(tenant_dir.join("warm_index"), b"not a directory").unwrap();

    store
        .shutdown()
        .expect_err("failed dense save must reach caller");
    let sealed = fs::read_dir(tenant_dir.join("segments"))
        .unwrap()
        .any(|entry| entry.unwrap().path().join("meta").exists());
    assert!(sealed, "failed save must not skip sealing the segment");
}

#[tokio::test]
async fn unloadable_model_falls_back_to_keyword_and_text_then_rebuilds() {
    let tenant = make_tenant();

    // 1. Hybrid store with unloadable model falls back to keyword index once and rebuilds later.
    let (store, dir, loads) = make_store_with_unloadable_model();
    let texts = [
        "zanzibar expedition left in june",
        "unrelated note about compilers",
        "harbor logistics memo",
    ];
    let mut ids = Vec::new();
    for text in texts {
        ids.push(Store::add(&store, make_chunk(&tenant, text)).await.unwrap());
    }
    let sparse = store.sparse_index().unwrap();
    sparse.commit().unwrap();
    assert_eq!(sparse.doc_count(&tenant).unwrap(), 3);
    assert_eq!(
        store.metadata.count_by_index_state(&tenant).unwrap(),
        (0, 3, 0)
    );

    let hits = store
        .search_with_scores(&tenant, "zanzibar", 3)
        .await
        .unwrap();
    assert_eq!(hits.first().map(|h| &h.0.chunk_id), Some(&ids[0]));
    assert_eq!(store.retrieval_mode(), "keyword_fallback");

    let response = crate::ops::handle_memory_search(
        &store,
        crate::ops::SearchParams {
            tenant_id: tenant.to_string(),
            query: "zanzibar".to_string(),
            k: 3,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let parsed: serde_json::Value =
        serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["scope_status"]["retrieval_mode"], "keyword_fallback");
    assert!(parsed["scope_status"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| {
            let s = w.as_str().unwrap_or_default();
            s.contains(MODEL_CAUSE) && s.contains("keyword")
        }));
    assert_eq!(loads.load(Ordering::SeqCst), 1);

    store.shutdown().unwrap();
    drop(store);
    let pairs: Vec<(ChunkId, &str)> = ids.into_iter().zip(texts).collect();
    rebuild_with_working_embedder(&dir, &tenant, &pairs).await;

    // 2. Dense-only store with unloadable model falls back to text_fallback and rebuilds later.
    let (mut dense_only, dir2) = make_test_store();
    embedding_revision::mark_current(dir2.path()).unwrap();
    let (embedder2, loads2) = unloadable_embedder();
    dense_only.dense_searcher = Some(Arc::new(
        DenseSearcher::with_embedder(
            embedder2,
            DenseSearchConfig {
                persist: false,
                ..Default::default()
            },
        )
        .with_base_path(dir2.path().to_path_buf()),
    ));
    let text = "zanzibar expedition left in june";
    let id = Store::add(&dense_only, make_chunk(&tenant, text))
        .await
        .unwrap();
    assert_eq!(
        dense_only.metadata.count_by_index_state(&tenant).unwrap(),
        (0, 1, 0)
    );
    let hits2 = dense_only
        .search_with_scores(&tenant, "zanzibar", 5)
        .await
        .unwrap();
    assert_eq!(hits2.len(), 1);
    assert_eq!(hits2[0].0.chunk_id, id);
    assert_eq!(dense_only.retrieval_mode(), "text_fallback");
    assert_eq!(loads2.load(Ordering::SeqCst), 1);
    dense_only.shutdown().unwrap();
    drop(dense_only);
    rebuild_with_working_embedder(&dir2, &tenant, &[(id, text)]).await;
}

#[tokio::test]
async fn rebuild_after_skipped_writes_embeds_only_chunks_without_vectors() {
    let dir = tempdir().unwrap();
    let tenant = make_tenant();
    let open = || {
        PersistentStore::open(PersistentStoreConfig {
            data_dir: dir.path().to_path_buf(),
            segment_max_chunks: 100,
            wal_checkpoint_interval: 10,
            enable_dense_search: false,
            enable_hybrid_search: false,
            backfill_hnsw_on_startup: false,
            ..Default::default()
        })
        .unwrap()
    };
    let dense_with = |embedder: Arc<dyn Embedder>| {
        Arc::new(
            DenseSearcher::with_embedder(embedder, DenseSearchConfig::default())
                .with_base_path(dir.path().to_path_buf()),
        )
    };
    embedding_revision::mark_current(dir.path()).unwrap();

    {
        let mut store = open();
        store.dense_searcher = Some(dense_with(Arc::new(MockEmbedder::new())));
        for text in ["alpha scheduler quota", "bravo wal replay", "charlie cache"] {
            Store::add(&store, make_chunk(&tenant, text)).await.unwrap();
        }
        store.shutdown().unwrap();
    }
    assert_eq!(
        embedding_revision_marker(dir.path()),
        crate::embeddings::EMBEDDING_REVISION.to_string()
    );

    {
        let mut store = open();
        let (embedder, _loads) = unloadable_embedder();
        store.dense_searcher = Some(dense_with(embedder));
        for text in ["delta eviction policy", "echo segment merge"] {
            Store::add(&store, make_chunk(&tenant, text)).await.unwrap();
        }
        store.shutdown().unwrap();
    }

    let embedded = Arc::new(AtomicUsize::new(0));
    let pending = embedding_revision::prepare(dir.path()).unwrap();
    assert!(pending);
    let mut store = open();
    let dense = dense_with(Arc::new(TextCountingEmbedder {
        inner: MockEmbedder::new(),
        texts: Arc::clone(&embedded),
    }));
    store.dense_searcher = Some(Arc::clone(&dense));
    store
        .embedding_rebuild_pending
        .store(pending, Ordering::Release);
    let RepairSchedule::Scheduled(done) = store.schedule_hnsw_repair(RepairKind::Startup) else {
        panic!("the repair must be scheduled");
    };
    assert!(done.await.unwrap());
    assert_eq!(dense.index_len(&tenant), 5);
    assert_eq!(embedded.load(Ordering::SeqCst), 2);
    assert_eq!(
        embedding_revision_marker(dir.path()),
        crate::embeddings::EMBEDDING_REVISION.to_string()
    );
}

#[tokio::test]
async fn embedding_rebuild_marker_write_semantics_and_failure_handling() {
    let tenant = make_tenant();
    let revision = crate::embeddings::EMBEDDING_REVISION;

    // 1. Working model never writes or touches the rebuild marker.
    let (mut ok_store, ok_dir) = make_test_store();
    embedding_revision::mark_current(ok_dir.path()).unwrap();
    fs::remove_file(ok_dir.path().join("embedding_revision")).unwrap();
    ok_store.dense_searcher = Some(Arc::new(
        DenseSearcher::with_embedder(Arc::new(MockEmbedder::new()), DenseSearchConfig::default())
            .with_base_path(ok_dir.path().to_path_buf()),
    ));
    Store::add(&ok_store, make_chunk(&tenant, "alpha scheduler quota"))
        .await
        .unwrap();
    ok_store.shutdown().unwrap();
    assert!(!ok_dir.path().join("embedding_revision").exists());

    // 2. First skipped write records rebuilding durably; later skipped writes in same process don't rewrite it.
    let (skip_store, skip_dir, _loads) = make_store_with_unloadable_model();
    assert_eq!(
        embedding_revision_marker(skip_dir.path()),
        revision.to_string()
    );
    Store::add(&skip_store, make_chunk(&tenant, "alpha scheduler quota"))
        .await
        .unwrap();
    assert_eq!(
        embedding_revision_marker(skip_dir.path()),
        format!("{revision} rebuilding")
    );
    embedding_revision::mark_current(skip_dir.path()).unwrap();
    Store::add(&skip_store, make_chunk(&tenant, "bravo wal replay"))
        .await
        .unwrap();
    assert_eq!(
        embedding_revision_marker(skip_dir.path()),
        revision.to_string()
    );

    // 3. Unwritable marker temp path leaves chunk in failed index state.
    let (fail_store, fail_dir, _loads) = make_store_with_unloadable_model();
    fs::create_dir(fail_dir.path().join("embedding_revision.tmp")).unwrap();
    Store::add(&fail_store, make_chunk(&tenant, "alpha scheduler quota"))
        .await
        .unwrap();
    assert_eq!(
        fail_store.metadata.count_by_index_state(&tenant).unwrap(),
        (0, 0, 1)
    );

    // 4. Repair pass that cannot load model leaves marker at `rebuilding` and tries load once.
    let (embedder, loads) = unloadable_embedder();
    let (rep_store, rep_dir, _t) = store_awaiting_embedding_rebuild(embedder).await;
    let RepairSchedule::Scheduled(done) = rep_store.schedule_hnsw_repair(RepairKind::Startup)
    else {
        panic!("the repair must be scheduled");
    };
    done.await.unwrap();
    assert!(rep_store.embedding_rebuild_pending.load(Ordering::Acquire));
    assert_eq!(
        embedding_revision_marker(rep_dir.path()),
        format!("{revision} rebuilding")
    );
    assert_eq!(loads.load(Ordering::SeqCst), 1);
}
