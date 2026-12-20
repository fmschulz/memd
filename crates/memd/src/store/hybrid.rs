//! Hybrid search coordinator
//!
//! Combines dense (semantic) and sparse (keyword) search with RRF fusion
//! and feature-based reranking for comprehensive retrieval.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::debug;

use super::dense::DenseSearcher;
use crate::error::{MemdError, Result};
use crate::index::{Bm25Index, SparseIndex};
use crate::retrieval::{
    ChunkWithMeta, FusionCandidate, FusionSource, RerankerConfig, RerankerContext, RerankerEngine,
    RerankerMode, RrfConfig, RrfFusion,
};
use crate::text::TextProcessor;
use crate::types::{ChunkId, ChunkType, TenantId};

/// Configuration for hybrid search
#[derive(Debug, Clone)]
pub struct HybridConfig {
    /// Number of candidates to fetch from dense search
    pub dense_k: usize,
    /// Number of candidates to fetch from sparse search
    pub sparse_k: usize,
    /// RRF configuration
    pub rrf: RrfConfig,
    /// Reranker configuration
    pub reranker: RerankerConfig,
    /// Apply metadata/query feature reranking after dense/sparse fusion.
    pub enable_rerank: bool,
    /// Enable sparse search (can be disabled for dense-only fallback)
    pub enable_sparse: bool,
}

impl Default for HybridConfig {
    fn default() -> Self {
        Self {
            dense_k: 100,
            sparse_k: 100,
            rrf: RrfConfig::default(),
            reranker: RerankerConfig::default(),
            enable_rerank: true,
            enable_sparse: true,
        }
    }
}

/// Sparse candidates to fetch when the dense side contributes `dense_k`
/// candidates. A dense side that cannot run counts as zero.
fn sparse_candidate_count(config: &HybridConfig, dense_k: usize, requested_k: usize) -> usize {
    if dense_k == 0 && !config.enable_rerank {
        requested_k
    } else {
        config.sparse_k
    }
}

/// Result from hybrid search (before packing)
#[derive(Debug, Clone)]
pub struct HybridSearchResult {
    pub chunk_id: ChunkId,
    pub final_score: f32,
    pub dense_rank: Option<usize>,
    pub sparse_rank: Option<usize>,
}

/// Context for search (project, preferences)
#[derive(Debug, Clone, Default)]
pub struct SearchContext {
    pub current_project: Option<String>,
    pub preferred_types: Vec<ChunkType>,
    /// Fixed wall-clock reference for reproducible recency scoring.
    pub ranking_time_ms: Option<i64>,
}

/// Timing breakdown for hybrid search
#[derive(Debug, Clone, Default)]
pub struct HybridTiming {
    pub dense_time: Duration,
    pub sparse_time: Duration,
    pub fusion_time: Duration,
    pub rerank_time: Duration,
    pub total_time: Duration,
}

/// Chunk metadata for reranking
pub struct ChunkMetaForRerank {
    pub chunk_id: ChunkId,
    pub rrf_score: f32,
    pub timestamp_created: i64,
    pub project_id: Option<String>,
    pub chunk_type: ChunkType,
    pub text: Option<String>,
}

/// Hybrid search coordinator
///
/// Combines dense (embedding-based) and sparse (BM25) search, fuses results
/// with RRF, and applies feature-based reranking.
pub struct HybridSearcher {
    dense: Option<Arc<DenseSearcher>>,
    sparse: Option<Arc<Bm25Index>>,
    text_processor: TextProcessor,
    fusion: RrfFusion,
    reranker: RerankerEngine,
    config: HybridConfig,
}

impl HybridSearcher {
    /// Borrow the sparse index if BM25 is enabled.
    pub fn sparse_index(&self) -> Option<&Arc<Bm25Index>> {
        self.sparse.as_ref()
    }

    /// Why the dense side cannot run, once an embedding call found that the
    /// model does not load. Searches then answer from the keyword index.
    pub fn dense_unavailable_reason(&self) -> Option<&str> {
        self.dense.as_ref()?.unavailable_reason()
    }

    /// Create a new hybrid searcher
    pub fn new(
        dense: Arc<DenseSearcher>,
        sparse: Option<Arc<Bm25Index>>,
        config: HybridConfig,
    ) -> Self {
        Self::from_parts(Some(dense), sparse, config)
    }

    /// Create a sparse-only searcher without loading an embedding model or
    /// dense index.
    pub fn new_sparse_only(sparse: Arc<Bm25Index>, mut config: HybridConfig) -> Self {
        config.dense_k = 0;
        Self::from_parts(None, Some(sparse), config)
    }

    fn from_parts(
        dense: Option<Arc<DenseSearcher>>,
        sparse: Option<Arc<Bm25Index>>,
        config: HybridConfig,
    ) -> Self {
        let fusion = RrfFusion::new(config.rrf.clone());
        let reranker = RerankerEngine::new(config.reranker.clone());

        Self {
            dense,
            sparse,
            text_processor: TextProcessor::new(),
            fusion,
            reranker,
            config,
        }
    }

    /// Effective reranker mode in use (after fallback handling).
    pub fn reranker_mode(&self) -> RerankerMode {
        self.reranker.mode()
    }

    pub fn rerank_enabled(&self) -> bool {
        self.config.enable_rerank
    }

    /// Index multiple chunks in dense+sparse indexes with batched operations.
    pub async fn index_batch(
        &self,
        tenant_id: &TenantId,
        chunks: &[(ChunkId, String)],
    ) -> Result<()> {
        if chunks.is_empty() {
            return Ok(());
        }

        if self.config.dense_k > 0 {
            let dense = self.dense.as_ref().ok_or_else(|| {
                MemdError::StorageError("dense search is not configured".to_string())
            })?;
            dense.index_batch(tenant_id, chunks).await?;
        }

        if self.config.enable_sparse {
            if let Some(ref sparse) = self.sparse {
                let sparse_items: Vec<(TenantId, ChunkId, Vec<String>)> = chunks
                    .iter()
                    .filter_map(|(chunk_id, text)| {
                        let processed = self.text_processor.process_chunk(text);
                        let sentences: Vec<String> =
                            processed.into_iter().map(|p| p.text).collect();
                        if sentences.is_empty() {
                            return None;
                        }
                        Some((tenant_id.clone(), chunk_id.clone(), sentences))
                    })
                    .collect();
                if !sparse_items.is_empty() {
                    sparse.insert_batch(&sparse_items)?;
                }
            }
        }

        debug!(
            tenant_id = %tenant_id,
            chunk_count = chunks.len(),
            sparse_enabled = self.config.enable_sparse,
            "indexed batch in hybrid searcher"
        );
        Ok(())
    }

    /// Remove chunk from indexes
    pub fn delete_chunk(&self, tenant_id: &TenantId, chunk_id: &ChunkId) -> Result<()> {
        // Delete from sparse if enabled
        if self.config.enable_sparse {
            if let Some(ref sparse) = self.sparse {
                sparse.delete(tenant_id, chunk_id)?;
            }
        }

        // Note: Dense index deletion is not currently supported by HnswIndex
        // The chunk will be orphaned but won't appear in results after
        // metadata is updated

        debug!(
            tenant_id = %tenant_id,
            chunk_id = %chunk_id,
            "deleted chunk from hybrid searcher"
        );

        Ok(())
    }

    /// Perform hybrid search with fusion and reranking
    pub async fn search(
        &self,
        tenant_id: &TenantId,
        query: &str,
        k: usize,
        context: Option<SearchContext>,
    ) -> Result<Vec<HybridSearchResult>> {
        let (results, _timing) = self
            .search_with_timing(tenant_id, query, k, context)
            .await?;
        Ok(results)
    }

    /// Search dense and sparse indexes directly, with timing information.
    pub async fn search_with_timing(
        &self,
        tenant_id: &TenantId,
        query: &str,
        k: usize,
        _context: Option<SearchContext>,
    ) -> Result<(Vec<HybridSearchResult>, HybridTiming)> {
        let total_start = Instant::now();
        let mut timing = HybridTiming::default();

        let dense_start = Instant::now();
        let mut dense_k = self.config.dense_k;
        let mut dense_results = if dense_k > 0 {
            let dense = self.dense.as_ref().ok_or_else(|| {
                MemdError::StorageError("dense search is not configured".to_string())
            })?;
            match dense
                .search_with_timing(tenant_id, query, dense_k.max(k))
                .await
            {
                Ok((dense_results, _embed_time, _search_time)) => dense_results,
                // The model cannot load: answer from the keyword index alone,
                // the same as a searcher built without a dense side.
                Err(MemdError::ModelUnavailable(_)) => {
                    dense_k = 0;
                    Vec::new()
                }
                Err(error) => return Err(error),
            }
        } else {
            Vec::new()
        };
        // Deduplicate dense hits and break score ties by ID before fusion.
        let mut seen = std::collections::HashSet::new();
        dense_results.retain(|result| seen.insert(result.chunk_id.clone()));
        dense_results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.chunk_id.cmp(&b.chunk_id))
        });
        timing.dense_time = dense_start.elapsed();

        // Step 2: Sparse search (if enabled)
        let sparse_start = Instant::now();
        let sparse_results = if self.config.enable_sparse {
            if let Some(ref sparse) = self.sparse {
                sparse.search(
                    tenant_id,
                    query,
                    sparse_candidate_count(&self.config, dense_k, k),
                )?
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        timing.sparse_time = sparse_start.elapsed();

        // Keep dense similarity scores when no lexical candidate matches.
        if sparse_results.is_empty() {
            let results = dense_results
                .into_iter()
                .take(k)
                .map(|result| HybridSearchResult {
                    chunk_id: result.chunk_id,
                    final_score: result.score,
                    dense_rank: None,
                    sparse_rank: None,
                })
                .collect();
            timing.total_time = total_start.elapsed();
            return Ok((results, timing));
        }

        // Step 3: Build fusion candidates
        let fusion_start = Instant::now();
        let mut candidates: Vec<FusionCandidate> = Vec::new();

        // Dense candidates
        for (rank, result) in dense_results.iter().enumerate() {
            candidates.push(FusionCandidate {
                chunk_id: result.chunk_id.clone(),
                source: FusionSource::Dense,
                rank: rank + 1, // 1-indexed
                source_score: result.score,
            });
        }

        // Sparse candidates
        for (rank, result) in sparse_results.iter().enumerate() {
            candidates.push(FusionCandidate {
                chunk_id: result.chunk_id.clone(),
                source: FusionSource::Sparse,
                rank: rank + 1, // 1-indexed
                source_score: result.score,
            });
        }

        // Fuse with RRF
        let fused = self.fusion.fuse(candidates);
        timing.fusion_time = fusion_start.elapsed();

        // Step 4: Rerank (simplified - without full metadata)
        // Full reranking with metadata requires store access, which is done at PersistentStore level
        let rerank_start = Instant::now();

        // Build results from fused
        let results: Vec<HybridSearchResult> = fused
            .into_iter()
            .take(k)
            .map(|f| HybridSearchResult {
                chunk_id: f.chunk_id,
                final_score: f.rrf_score,
                dense_rank: f.dense_rank,
                sparse_rank: f.sparse_rank,
            })
            .collect();

        timing.rerank_time = rerank_start.elapsed();
        timing.total_time = total_start.elapsed();

        debug!(
            tenant_id = %tenant_id,
            query_len = query.len(),
            dense_count = dense_results.len(),
            sparse_count = sparse_results.len(),
            result_count = results.len(),
            dense_ms = timing.dense_time.as_millis(),
            sparse_ms = timing.sparse_time.as_millis(),
            fusion_ms = timing.fusion_time.as_millis(),
            total_ms = timing.total_time.as_millis(),
            "hybrid search completed"
        );

        Ok((results, timing))
    }

    /// Rerank results with full metadata and query context.
    pub fn rerank_with_metadata_for_query(
        &self,
        query: &str,
        results: Vec<HybridSearchResult>,
        chunks_meta: Vec<ChunkMetaForRerank>,
        context: Option<SearchContext>,
    ) -> Vec<HybridSearchResult> {
        if chunks_meta.is_empty() {
            return results;
        }

        let mut reranker_context = match context {
            Some(ctx) => {
                let base = ctx
                    .ranking_time_ms
                    .map(RerankerContext::at)
                    .unwrap_or_else(RerankerContext::now)
                    .with_preferred_types(ctx.preferred_types);
                if let Some(project) = ctx.current_project {
                    base.with_project(project)
                } else {
                    base
                }
            }
            None => RerankerContext::now(),
        };
        if !query.trim().is_empty() {
            reranker_context = reranker_context.with_query(query);
        }

        let chunks_with_meta: Vec<ChunkWithMeta> = chunks_meta
            .into_iter()
            .map(|meta| ChunkWithMeta {
                chunk_id: meta.chunk_id,
                rrf_score: meta.rrf_score,
                timestamp_created: meta.timestamp_created,
                project_id: meta.project_id,
                chunk_type: meta.chunk_type,
                text: meta.text,
            })
            .collect();

        let ranked = self.reranker.rerank(chunks_with_meta, &reranker_context);

        ranked
            .into_iter()
            .map(|r| {
                let original = results.iter().find(|orig| orig.chunk_id == r.chunk_id);

                HybridSearchResult {
                    chunk_id: r.chunk_id,
                    final_score: r.final_score,
                    dense_rank: original.and_then(|o| o.dense_rank),
                    sparse_rank: original.and_then(|o| o.sparse_rank),
                }
            })
            .collect()
    }

    /// Check if sparse search is enabled
    pub fn sparse_enabled(&self) -> bool {
        self.config.enable_sparse && self.sparse.is_some()
    }

    /// Get reference to text processor
    pub fn text_processor(&self) -> &TextProcessor {
        &self.text_processor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embeddings::{Embedder, MockEmbedder};
    use crate::store::DenseSearchConfig;

    struct RankingEmbedder(crate::embeddings::EmbeddingConfig);

    #[async_trait::async_trait]
    impl Embedder for RankingEmbedder {
        async fn embed_texts(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|text| match *text {
                    "alpha" => vec![1.0, 0.0],
                    "beta keyword" => vec![0.8, 0.6],
                    _ => vec![0.0, 1.0],
                })
                .collect())
        }

        async fn embed_query(&self, _query: &str) -> Result<Vec<f32>> {
            Ok(vec![1.0, 0.0])
        }

        fn dimension(&self) -> usize {
            2
        }

        fn config(&self) -> &crate::embeddings::EmbeddingConfig {
            &self.0
        }
    }

    #[tokio::test]
    async fn uncached_retrieval_preserves_cosine_and_dense_overfetch() {
        for (query, sparse_enabled) in [("absent", false), ("absent", true), ("keyword", true)] {
            let embedder = Arc::new(RankingEmbedder(crate::embeddings::EmbeddingConfig {
                dimension: 2,
                ..Default::default()
            }));
            let mut dense_config = DenseSearchConfig {
                persist: false,
                ..Default::default()
            };
            dense_config.hnsw.dimension = 2;
            let dense = Arc::new(DenseSearcher::with_embedder(embedder, dense_config));
            let sparse = sparse_enabled.then(|| Arc::new(Bm25Index::new().unwrap()));
            let searcher = HybridSearcher::new(
                dense,
                sparse,
                HybridConfig {
                    dense_k: 1,
                    enable_sparse: sparse_enabled,
                    ..Default::default()
                },
            );
            let tenant = make_tenant();
            let alpha = ChunkId::new();
            let beta = ChunkId::new();
            let gamma = ChunkId::new();
            searcher
                .index_batch(
                    &tenant,
                    &[
                        (alpha.clone(), "alpha".to_string()),
                        (beta.clone(), "beta keyword".to_string()),
                        (gamma, "gamma".to_string()),
                    ],
                )
                .await
                .unwrap();
            let results = searcher.search(&tenant, query, 2, None).await.unwrap();
            assert_eq!(results.len(), 2);
            if query == "keyword" {
                assert_eq!(results[0].chunk_id, beta);
                assert_eq!(results[1].chunk_id, alpha);
                assert!((results[0].final_score - (1.0 / 62.0 + 1.0 / 61.0)).abs() < 1e-6);
                assert!((results[1].final_score - 1.0 / 61.0).abs() < 1e-6);
            } else {
                assert_eq!(results[0].chunk_id, alpha);
                assert_eq!(results[1].chunk_id, beta);
                assert!((results[0].final_score - 1.0).abs() < 1e-6);
                assert!((results[1].final_score - 0.8).abs() < 1e-6);
                assert!(results
                    .iter()
                    .all(|result| result.dense_rank.is_none() && result.sparse_rank.is_none()));
            }
        }
    }

    fn make_test_hybrid_searcher(enable_sparse: bool) -> HybridSearcher {
        let embedder = Arc::new(MockEmbedder::new()); // Uses default config (1024 dims)
        let dense_config = DenseSearchConfig {
            persist: false,
            ..Default::default()
        };
        let dense = Arc::new(DenseSearcher::with_embedder(embedder, dense_config));

        let sparse = if enable_sparse {
            Some(Arc::new(Bm25Index::new().unwrap()))
        } else {
            None
        };

        let config = HybridConfig {
            enable_sparse,
            ..Default::default()
        };

        HybridSearcher::new(dense, sparse, config)
    }

    fn make_tenant() -> TenantId {
        TenantId::new("test_tenant").unwrap()
    }

    #[test]
    fn sparse_only_search_fetches_only_the_requested_candidates() {
        let sparse_only = HybridConfig {
            dense_k: 0,
            sparse_k: 200,
            enable_rerank: false,
            ..HybridConfig::default()
        };
        assert_eq!(
            sparse_candidate_count(&sparse_only, sparse_only.dense_k, 80),
            80
        );

        let reranked_sparse = HybridConfig {
            dense_k: 0,
            sparse_k: 200,
            enable_rerank: true,
            ..HybridConfig::default()
        };
        assert_eq!(
            sparse_candidate_count(&reranked_sparse, reranked_sparse.dense_k, 80),
            200
        );

        let hybrid = HybridConfig {
            dense_k: 100,
            sparse_k: 200,
            ..HybridConfig::default()
        };
        assert_eq!(sparse_candidate_count(&hybrid, hybrid.dense_k, 80), 200);
    }

    #[tokio::test]
    async fn hybrid_index_search_delete_timing_sparse_toggle_and_isolation() {
        let defaults = HybridConfig::default();
        assert_eq!(defaults.dense_k, 100);
        assert_eq!(defaults.sparse_k, 100);
        assert!(defaults.enable_sparse);

        let searcher = make_test_hybrid_searcher(true);
        let tenant_a = TenantId::new("tenant_a").unwrap();
        let tenant_b = TenantId::new("tenant_b").unwrap();
        let id_alpha = ChunkId::new();
        let id_beta = ChunkId::new();
        let id_secret = ChunkId::new();

        searcher
            .index_batch(
                &tenant_a,
                &[
                    (
                        id_alpha.clone(),
                        "The XyzSpecialFunctionName parseConfig reads configuration files"
                            .to_string(),
                    ),
                    (
                        id_beta.clone(),
                        "The beta formatter emits markdown output".to_string(),
                    ),
                    (
                        id_secret.clone(),
                        "deletable secret data for tenant A only".to_string(),
                    ),
                ],
            )
            .await
            .unwrap();

        assert_eq!(
            searcher
                .search(&tenant_a, "XyzSpecialFunctionName", 10, None)
                .await
                .unwrap()[0]
                .chunk_id,
            id_alpha
        );
        assert_eq!(
            searcher
                .search(&tenant_a, "beta formatter", 10, None)
                .await
                .unwrap()[0]
                .chunk_id,
            id_beta
        );

        let (timed, timing) = searcher
            .search_with_timing(&tenant_a, "parseConfig", 10, None)
            .await
            .unwrap();
        assert!(timing.total_time >= timing.dense_time && !timed.is_empty());

        // Empty query must not panic; tenant_b must not see tenant_a sparse hits.
        let _ = searcher.search(&tenant_a, "", 10, None).await;
        let b_hits = searcher
            .search(&tenant_b, "secret", 10, None)
            .await
            .unwrap();
        assert!(!b_hits.iter().any(|r| r.sparse_rank.is_some()));

        // Delete removes chunk from sparse index.
        searcher.delete_chunk(&tenant_a, &id_secret).unwrap();
        if let Some(ref sparse) = searcher.sparse {
            assert!(sparse
                .search(&tenant_a, "deletable", 10)
                .unwrap()
                .is_empty());
        }

        // Sparse-disabled searcher runs dense-only.
        let dense_only = make_test_hybrid_searcher(false);
        let cid = ChunkId::new();
        dense_only
            .index_batch(&make_tenant(), &[(cid, "some content".to_string())])
            .await
            .unwrap();
        assert!(!dense_only.sparse_enabled());
        let dense_hits = dense_only
            .search(&make_tenant(), "content", 10, None)
            .await
            .unwrap();
        assert!(dense_hits.is_empty() || dense_hits[0].sparse_rank.is_none());
    }

    #[tokio::test]
    async fn hybrid_rerank_feature_and_cross_encoder() {
        let searcher = make_test_hybrid_searcher(true);
        let c1 = ChunkId::new();
        let c2 = ChunkId::new();
        let now_ms = 1_700_000_000_000i64;
        let reranked = searcher.rerank_with_metadata_for_query(
            "",
            vec![
                HybridSearchResult {
                    chunk_id: c1.clone(),
                    final_score: 0.5,
                    dense_rank: Some(1),
                    sparse_rank: Some(2),
                },
                HybridSearchResult {
                    chunk_id: c2.clone(),
                    final_score: 0.4,
                    dense_rank: Some(2),
                    sparse_rank: Some(1),
                },
            ],
            vec![
                ChunkMetaForRerank {
                    chunk_id: c1.clone(),
                    rrf_score: 0.5,
                    timestamp_created: now_ms - 7 * 86_400_000,
                    project_id: None,
                    chunk_type: ChunkType::Doc,
                    text: None,
                },
                ChunkMetaForRerank {
                    chunk_id: c2.clone(),
                    rrf_score: 0.4,
                    timestamp_created: now_ms,
                    project_id: Some("p".to_string()),
                    chunk_type: ChunkType::Code,
                    text: None,
                },
            ],
            Some(SearchContext {
                current_project: Some("p".to_string()),
                preferred_types: vec![ChunkType::Code],
                ranking_time_ms: Some(now_ms),
            }),
        );
        assert_eq!(reranked.len(), 2);

        let ce_searcher = HybridSearcher::new(
            Arc::new(DenseSearcher::with_embedder(
                Arc::new(MockEmbedder::new()),
                DenseSearchConfig {
                    persist: false,
                    ..Default::default()
                },
            )),
            None,
            HybridConfig {
                enable_sparse: false,
                reranker: RerankerConfig {
                    mode: RerankerMode::CrossEncoder,
                    rrf_weight: 0.2,
                    recency_weight: 0.0,
                    recency_half_life_days: 7.0,
                    project_weight: 0.0,
                    type_weight: 0.0,
                    query_text_weight: 0.0,
                    cross_encoder_weight: 1.0,
                },
                ..Default::default()
            },
        );
        let ce = ce_searcher.rerank_with_metadata_for_query(
            "query aware retrieval",
            vec![
                HybridSearchResult {
                    chunk_id: c1.clone(),
                    final_score: 0.5,
                    dense_rank: Some(1),
                    sparse_rank: None,
                },
                HybridSearchResult {
                    chunk_id: c2.clone(),
                    final_score: 0.5,
                    dense_rank: Some(2),
                    sparse_rank: None,
                },
            ],
            vec![
                ChunkMetaForRerank {
                    chunk_id: c1.clone(),
                    rrf_score: 0.5,
                    timestamp_created: 0,
                    project_id: None,
                    chunk_type: ChunkType::Doc,
                    text: Some("hybrid retrieval with query-aware ranking".to_string()),
                },
                ChunkMetaForRerank {
                    chunk_id: c2,
                    rrf_score: 0.5,
                    timestamp_created: 0,
                    project_id: None,
                    chunk_type: ChunkType::Doc,
                    text: Some("totally unrelated text".to_string()),
                },
            ],
            None,
        );
        assert_eq!(ce.len(), 2);
        #[cfg(feature = "cross-encoder-reranker")]
        assert_eq!(ce[0].chunk_id, c1);
        #[cfg(not(feature = "cross-encoder-reranker"))]
        assert_eq!(ce_searcher.reranker_mode(), RerankerMode::Feature);
    }
}
