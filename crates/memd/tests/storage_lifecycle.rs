//! Consolidated storage, rollover, chunking, ingestion mode, embedding model
//! defaults, visibility filter, lifecycle overlay, expiry sweep & history
//! promotion, fuzzy dedup, write preparation parity, segment merge/finalize,
//! HNSW persistence, and usage ledger integration tests.

mod common;

mod rollover_and_chunking {
    use memd::store::persistent::{PersistentStore, PersistentStoreConfig};
    use memd::store::Store;
    use memd::types::{ChunkType, MemoryChunk, TenantId};
    use tempfile::tempdir;

    fn make_chunk(tenant: &TenantId, text: &str) -> MemoryChunk {
        MemoryChunk::new(tenant.clone(), text, ChunkType::Doc)
    }

    fn rollover_config(dir: &std::path::Path) -> PersistentStoreConfig {
        PersistentStoreConfig {
            data_dir: dir.to_path_buf(),
            segment_max_chunks: 1,
            wal_checkpoint_interval: 10,
            enable_dense_search: false,
            enable_hybrid_search: false,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn rollover_batch_sequential_and_restart_recovery_keep_chunks_readable() {
        // 1. Mid-batch rollover: 3 chunks with segment_max_chunks=1.
        let batch_dir = tempdir().unwrap();
        let store = PersistentStore::open(rollover_config(batch_dir.path())).unwrap();
        let tenant = TenantId::new("bug_b_tenant").unwrap();
        let ids = store
            .add_batch(vec![
                make_chunk(&tenant, "alpha chunk content"),
                make_chunk(&tenant, "bravo chunk content"),
                make_chunk(&tenant, "charlie chunk content"),
            ])
            .await
            .unwrap();
        assert_eq!(ids.len(), 3);
        for (idx, id) in ids.iter().enumerate() {
            assert!(
                store.get(&tenant, id).await.unwrap().is_some(),
                "get_chunk returned None for batch chunk {idx} (id={id})"
            );
        }

        // 2. Sequential add calls spanning rollover + restart recovery.
        let seq_dir = tempdir().unwrap();
        let seq_cfg = rollover_config(seq_dir.path());
        let seq_tenant = TenantId::new("bug_b_restart").unwrap();
        let (first_id, second_id, third_id) = {
            let store = PersistentStore::open(seq_cfg.clone()).unwrap();
            let first = store
                .add(make_chunk(&seq_tenant, "first finalized"))
                .await
                .unwrap();
            let second = store
                .add(make_chunk(&seq_tenant, "second finalized"))
                .await
                .unwrap();
            let third = store
                .add(make_chunk(&seq_tenant, "third active"))
                .await
                .unwrap();
            for (label, id) in [("first", &first), ("second", &second), ("third", &third)] {
                assert!(
                    store.get(&seq_tenant, id).await.unwrap().is_some(),
                    "{label} chunk unreadable after rollover"
                );
            }
            (first, second, third)
        };

        // Reopen store — simulates fresh daemon loading finalized segments from disk.
        let reopened = PersistentStore::open(seq_cfg).unwrap();
        for (label, id) in [
            ("first", &first_id),
            ("second", &second_id),
            ("third", &third_id),
        ] {
            assert!(
                reopened.get(&seq_tenant, id).await.unwrap().is_some(),
                "restart must recover {label} chunk via load_segments or on-demand open"
            );
        }
    }

    #[tokio::test]
    async fn persistent_store_chunks_long_document() {
        let temp_dir = tempdir().unwrap();
        let config = PersistentStoreConfig {
            data_dir: temp_dir.path().to_path_buf(),
            ..PersistentStoreConfig::default()
        };
        let store = PersistentStore::open(config).unwrap();

        let long_text = "A".repeat(1500);
        let tenant_id = TenantId::new("test_tenant").unwrap();
        let chunk = MemoryChunk::new(tenant_id.clone(), &long_text, ChunkType::Code);
        let chunk_id = store.add(chunk).await.unwrap();

        assert!(
            store.get(&tenant_id, &chunk_id).await.unwrap().is_some(),
            "failed to retrieve chunk"
        );
        let search_results = store.search(&tenant_id, "AAAA", 20).await.unwrap();
        let chunked_results: Vec<_> = search_results
            .iter()
            .filter(|c| c.tags.iter().any(|t| t.starts_with("chunk_index:")))
            .collect();
        assert!(
            !chunked_results.is_empty(),
            "expected chunking to occur for 1500 char document"
        );
    }
}

mod ingestion_mode {
    use memd::store::metadata::MetadataStore;
    use memd::store::Store;
    use memd::types::{ChunkId, IngestionMode};

    use crate::common::*;

    #[tokio::test]
    async fn single_add_ingestion_modes_validation_and_review_windows() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent");
        let fourteen_days_ms: i64 = 14 * 24 * 3600 * 1000;

        // 1. mode=conversation persists label and defaults 14d review_after_ms.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let r = call_tool(
            &server,
            "memory.add",
            serde_json::json!({
                "tenant_id": "t",
                "text": "session note default review",
                "type": "doc",
                "mode": "conversation",
            }),
        )
        .await;
        let id = ChunkId::parse(parse_result_text(&r)["chunk_id"].as_str().unwrap()).unwrap();
        let meta = ps.metadata().get(&tenant("t"), &id).unwrap().unwrap();
        assert_eq!(meta.ingestion_mode, IngestionMode::Conversation);
        let resolved = ps
            .get_with_lifecycle(&tenant("t"), &id)
            .await
            .unwrap()
            .unwrap();
        let review = resolved
            .lifecycle
            .review_after_ms
            .expect("conversation mode must default review_after_ms");
        let drift = (review - (now_ms + fourteen_days_ms)).abs();
        assert!(drift < 5_000, "review_after_ms drift > 5s: drift={drift}");

        // 2. Explicit review_after_ms overrides conversation default.
        let explicit = 1_900_000_000_000_i64;
        let r = call_tool(
            &server,
            "memory.add",
            serde_json::json!({
                "tenant_id": "t",
                "text": "session note explicit review",
                "type": "doc",
                "mode": "conversation",
                "review_after_ms": explicit,
            }),
        )
        .await;
        let id = ChunkId::parse(parse_result_text(&r)["chunk_id"].as_str().unwrap()).unwrap();
        let resolved = ps
            .get_with_lifecycle(&tenant("t"), &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.lifecycle.review_after_ms, Some(explicit));

        // 3. Omitted mode and explicit mode=document persist Document with no default review window.
        for (text, mode_val) in [
            ("doc chunk omitted mode", None),
            ("doc chunk explicit mode", Some("document")),
        ] {
            let mut args = serde_json::json!({
                "tenant_id": "t",
                "text": text,
                "type": "doc",
            });
            if let Some(mode) = mode_val {
                args["mode"] = serde_json::json!(mode);
            }
            let r = call_tool(&server, "memory.add", args).await;
            let id = ChunkId::parse(parse_result_text(&r)["chunk_id"].as_str().unwrap()).unwrap();
            let meta = ps.metadata().get(&tenant("t"), &id).unwrap().unwrap();
            assert_eq!(meta.ingestion_mode, IngestionMode::Document);
            let resolved = ps
                .get_with_lifecycle(&tenant("t"), &id)
                .await
                .unwrap()
                .unwrap();
            assert!(
                resolved.lifecycle.review_after_ms.is_none(),
                "document mode must not auto-populate review_after_ms"
            );
        }

        // 4. Invalid ingestion mode is rejected.
        let r = call_tool(
            &server,
            "memory.add",
            serde_json::json!({
                "tenant_id": "t",
                "text": "x",
                "type": "doc",
                "mode": "shoutcast",
            }),
        )
        .await;
        let err = parse_error(&r).expect("error envelope");
        assert!(
            err.1.to_lowercase().contains("ingestion mode")
                || err.1.to_lowercase().contains("mode"),
            "expected 'mode'-related error message, got: {}",
            err.1
        );
    }

    #[tokio::test]
    async fn add_batch_with_mode_conversation_applies_default_review_window() {
        let (server, _tmp) = test_server().await;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let r = call_tool(
            &server,
            "memory.add_batch",
            serde_json::json!({
                "tenant_id": "t",
                "chunks": [
                    { "text": "session note one", "type": "doc", "mode": "conversation" },
                    { "text": "session note two", "type": "doc", "mode": "conversation" },
                ],
            }),
        )
        .await;
        let ids: Vec<String> = parse_result_text(&r)["chunk_ids"]
            .as_array()
            .expect("chunk_ids")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids.len(), 2);

        let ps = server.store().as_persistent().expect("persistent");
        let fourteen_days_ms: i64 = 14 * 24 * 3600 * 1000;
        for id_str in &ids {
            let id = ChunkId::parse(id_str).expect("valid");
            let resolved = ps
                .get_with_lifecycle(&tenant("t"), &id)
                .await
                .unwrap()
                .unwrap();
            let review = resolved
                .lifecycle
                .review_after_ms
                .expect("conversation batch row must default review_after_ms");
            assert!(
                (review - (now_ms + fourteen_days_ms)).abs() < 5_000,
                "review drift > 5s for {id}"
            );
            let meta = ps.metadata().get(&tenant("t"), &id).unwrap().unwrap();
            assert_eq!(meta.ingestion_mode, IngestionMode::Conversation);
        }
    }
}

mod embedding_model_default {
    use std::path::Path;
    use std::process::{Command, Output};

    const MINILM: &str = "sentence-transformers/all-MiniLM-L6-v2";
    const BGE_SMALL: &str = "BAAI/bge-small-en-v1.5";
    const BGE_BASE: &str = "BAAI/bge-base-en-v1.5";
    const CHUNK_ID: &str = "00000000-0000-0000-0000-000000000001";

    fn open_writer(data_dir: &Path, home: &Path, model_flag: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_memd"));
        command.env("HOME", home).env("XDG_CACHE_HOME", home);
        command.env_remove("MEMD_BACKFILL_HNSW_ON_STARTUP");
        command.arg("--data-dir").arg(data_dir);
        if let Some(model) = model_flag {
            command.args(["--embedding-model", model]);
        }
        command
            .args(["delete", "--tenant-id", "t", "--chunk-id", CHUNK_ID])
            .args(["--warm", "off"])
            .output()
            .expect("run memd")
    }

    fn marker(data_dir: &Path) -> Option<String> {
        std::fs::read_to_string(data_dir.join("embedding_model"))
            .ok()
            .map(|text| text.trim().to_string())
    }

    fn stdout(output: &Output) -> String {
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn stderr(output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn store_marked(model: &str) -> (tempfile::TempDir, tempfile::TempDir) {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("embedding_model"), format!("{model}\n")).unwrap();
        (data, home)
    }

    fn assert_ran(output: &Output) {
        assert!(output.status.success(), "stderr: {}", stderr(output));
        assert!(
            stdout(output).contains("\"deleted\": false"),
            "stdout: {}",
            stdout(output)
        );
        assert!(
            stderr(output).trim().is_empty(),
            "stderr: {}",
            stderr(output)
        );
    }

    fn write_dense_index(data_dir: &Path, dimension: usize) -> (std::path::PathBuf, Vec<u8>) {
        std::fs::write(
            data_dir.join("embedding_revision"),
            format!("{}\n", memd::embeddings::EMBEDDING_REVISION),
        )
        .unwrap();
        let index = data_dir.join("tenants/t/warm_index");
        std::fs::create_dir_all(&index).unwrap();
        let mut cache = memd::index::EmbeddingCache::new(dimension);
        cache.insert(0, &vec![0.25; dimension]).unwrap();
        let file = index.join("embeddings.bin");
        cache.save_to(&file).unwrap();
        let bytes = std::fs::read(&file).unwrap();
        (file, bytes)
    }

    #[test]
    fn embedding_model_marker_defaults_persistence_mismatch_and_help() {
        // New store defaults to bge-small; explicit flag records that model.
        for (flag, expected) in [(None, BGE_SMALL), (Some("all-minilm"), MINILM)] {
            let data = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            assert_ran(&open_writer(data.path(), home.path(), flag));
            assert_eq!(marker(data.path()).as_deref(), Some(expected));
        }

        // Existing marked store keeps its recorded model without a flag.
        for model in [MINILM, BGE_SMALL] {
            let (data, home) = store_marked(model);
            assert_ran(&open_writer(data.path(), home.path(), None));
            assert_eq!(marker(data.path()).as_deref(), Some(model));
        }

        // Explicit flag differing from marked store fails cleanly without changing marker.
        let (data, home) = store_marked(MINILM);
        let refused = open_writer(data.path(), home.path(), Some("bge-small"));
        assert_eq!(
            refused.status.code(),
            Some(1),
            "stderr: {}",
            stderr(&refused)
        );
        let msg = stderr(&refused);
        assert!(
            msg.contains(&format!(
                "was built with embedding model {MINILM}, but the active model is {BGE_SMALL}."
            )),
            "{msg}"
        );
        assert!(stdout(&refused).trim().is_empty());
        assert_eq!(marker(data.path()).as_deref(), Some(MINILM));

        // `--help` names no fixed [default] for --embedding-model.
        let help_out = Command::new(env!("CARGO_BIN_EXE_memd"))
            .arg("--help")
            .output()
            .expect("run memd --help");
        assert!(help_out.status.success(), "stderr: {}", stderr(&help_out));
        let help = stdout(&help_out);
        let (_, rest) = help
            .split_once("--embedding-model")
            .expect("help lists --embedding-model");
        let (section, _) = rest
            .split_once("--search-variant")
            .expect("help lists --search-variant after it");
        assert!(!section.contains("[default"), "{section}");
        let section = section.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            section.contains(
                "Without this flag a store keeps the model it records, and a new store uses bge-small."
            ),
            "{section}"
        );
    }

    #[test]
    fn unmarked_store_without_a_flag_keeps_the_model_of_its_vector_width() {
        for (dimension, model) in [(384, MINILM), (768, BGE_BASE)] {
            let data = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            let (file, vectors) = write_dense_index(data.path(), dimension);
            assert_ran(&open_writer(data.path(), home.path(), None));
            assert_eq!(marker(data.path()).as_deref(), Some(model), "{dimension}-d");
            assert_eq!(std::fs::read(file).unwrap(), vectors, "{dimension}-d");
        }
    }

    #[test]
    fn failed_switch_keeps_the_old_marker_and_dense_index() {
        let (data, home) = store_marked(MINILM);
        let (file, vectors) = write_dense_index(data.path(), 384);
        let blocker = home.path().join("not-a-directory");
        std::fs::write(&blocker, b"x").unwrap();

        let output = Command::new(env!("CARGO_BIN_EXE_memd"))
            .env("HOME", home.path())
            .env("XDG_CACHE_HOME", blocker.join("cache"))
            .env("MEMD_BACKFILL_HNSW_ON_STARTUP", "1")
            .arg("--data-dir")
            .arg(data.path())
            .args(["--embedding-model", "bge-small"])
            .args(["delete", "--tenant-id", "t", "--chunk-id", CHUNK_ID])
            .args(["--warm", "off"])
            .output()
            .expect("run memd");
        assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr(&output));
        let message = stderr(&output);
        assert!(
            message.contains(
                "failed to create persistent store: embedding error: not switching the dense index \
                 to BAAI/bge-small-en-v1.5: the model failed to load"
            ),
            "{message}"
        );
        assert!(
            message.contains("the existing index and model marker are unchanged"),
            "{message}"
        );
        assert!(stdout(&output).trim().is_empty());
        assert_eq!(marker(data.path()).as_deref(), Some(MINILM));
        assert_eq!(std::fs::read(file).unwrap(), vectors);
    }
}

mod visibility_and_lifecycle {
    use std::collections::HashSet;
    use std::sync::Arc;

    use memd::omf::export::{export_omf, ExportOptions};
    use memd::store::memory::MemoryStore;
    use memd::store::metadata::MetadataStore;
    use memd::store::Store;
    use memd::types::lifecycle::{LifecycleDelta, MemoryTier};
    use memd::types::{ChunkId, ChunkStatus, ChunkType, MemoryChunk};
    use serde_json::json;

    use crate::common::*;

    fn hit_ids(resp: &serde_json::Value) -> Vec<String> {
        parse_result_text(resp)["results"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|r| r.get("chunk_id").and_then(|v| v.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn candidate_is_hidden_even_with_every_public_include_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let store = persistent_store(tmp.path()).await;
        let t = tenant("t");
        let visible = store
            .add(MemoryChunk::new(
                t.clone(),
                "candidate visibility payload",
                ChunkType::Doc,
            ))
            .await
            .unwrap();
        let candidate = store
            .add_chunk_with_lifecycle(
                MemoryChunk::new(
                    t.clone(),
                    "candidate visibility payload staged",
                    ChunkType::Doc,
                )
                .with_status(ChunkStatus::Candidate),
                LifecycleDelta::default(),
            )
            .await
            .unwrap();

        let server = Arc::new(TestServer::new(
            memd::config::Config {
                data_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
            store.clone(),
        ));
        let response = call_tool(
            &server,
            "memory.search",
            json!({
                "tenant_id": "t",
                "query": "candidate visibility payload",
                "k": 20,
                "include_superseded": true,
                "include_expired": true,
                "include_history": true
            }),
        )
        .await;
        let hits = hit_ids(&response);
        assert!(
            hits.contains(&visible.to_string()),
            "visible missing: {hits:?}"
        );
        assert!(
            !hits.contains(&candidate.to_string()),
            "candidate leaked through permissive search: {hits:?}"
        );

        let listed = store.list_chunks(&t, 20, 0).await.unwrap();
        assert!(listed.iter().all(|chunk| chunk.chunk_id != candidate));

        let export = export_omf(&store, &t, ExportOptions::default())
            .await
            .unwrap();
        assert!(export
            .memories
            .iter()
            .all(|memory| memory.content != "candidate visibility payload staged"));

        let health = store.metadata().health_snapshot(&t, None, 10).unwrap();
        assert_eq!(health.counts.active_chunks, 1);
        assert_eq!(health.counts.candidate_chunks, 1);
        assert!(store
            .metadata()
            .list_lifecycle_hidden(&t)
            .unwrap()
            .contains(&candidate));
    }

    #[tokio::test]
    async fn search_visibility_hides_superseded_history_and_expired_with_refill_and_opt_ins() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent");
        let t = tenant("t");

        // Seed 12 chunks matching "payload", supersede the first 3 with "payload" replacements.
        let mut ids = Vec::new();
        for i in 0..12 {
            let id = add_chunk(&server, "t", &format!("payload row {i}")).await;
            ids.push(id.to_string());
        }
        let superseded: Vec<String> = ids.iter().take(3).cloned().collect();
        for old in &superseded {
            call_tool(
                &server,
                "memory.supersede",
                json!({
                    "tenant_id": "t",
                    "old_chunk_id": old,
                    "new_text": format!("payload replacement for {old}"),
                    "type": "doc"
                }),
            )
            .await;
        }

        // Also seed a History-tier chunk and a wall-clock-expired chunk.
        let buried = ps
            .add(MemoryChunk::new(
                t.clone(),
                "buried payload",
                ChunkType::Doc,
            ))
            .await
            .unwrap();
        ps.update_lifecycle(
            &t,
            &buried,
            &LifecycleDelta {
                tier: Some(MemoryTier::History),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let expired = ps
            .add(MemoryChunk::new(
                t.clone(),
                "expiring payload",
                ChunkType::Doc,
            ))
            .await
            .unwrap();
        ps.update_lifecycle(
            &t,
            &expired,
            &LifecycleDelta {
                expires_at_ms: Some(Some(1)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Default search: hides superseded, history, expired, and refills k=10.
        let default_hits = hit_ids(
            &call_tool(
                &server,
                "memory.search",
                json!({ "tenant_id": "t", "query": "payload", "k": 10 }),
            )
            .await,
        );
        assert_eq!(
            default_hits.len(),
            10,
            "oversample-and-refill must preserve k=10: {default_hits:?}"
        );
        for s in &superseded {
            assert!(!default_hits.contains(s), "superseded {s} leaked");
        }
        assert!(
            !default_hits.contains(&buried.to_string()),
            "history leaked"
        );
        assert!(
            !default_hits.contains(&expired.to_string()),
            "expired leaked"
        );

        // Individual opt-ins surface their respective category.
        let with_sup = hit_ids(
            &call_tool(
                &server,
                "memory.search",
                json!({ "tenant_id": "t", "query": "payload", "k": 30, "include_superseded": true }),
            )
            .await,
        );
        assert!(with_sup.contains(&superseded[0]));
        assert!(!with_sup.contains(&buried.to_string()));
        assert!(!with_sup.contains(&expired.to_string()));

        let with_hist = hit_ids(
            &call_tool(
                &server,
                "memory.search",
                json!({ "tenant_id": "t", "query": "payload", "k": 30, "include_history": true }),
            )
            .await,
        );
        assert!(with_hist.contains(&buried.to_string()));

        let with_exp = hit_ids(
            &call_tool(
                &server,
                "memory.search",
                json!({ "tenant_id": "t", "query": "payload", "k": 30, "include_expired": true }),
            )
            .await,
        );
        assert!(with_exp.contains(&expired.to_string()));

        // All-permissive flags disable oversample multiplier while returning every live & hidden row.
        let all_hits = hit_ids(
            &call_tool(
                &server,
                "memory.search",
                json!({
                    "tenant_id": "t",
                    "query": "payload",
                    "k": 30,
                    "include_superseded": true,
                    "include_expired": true,
                    "include_history": true
                }),
            )
            .await,
        );
        for id in &ids {
            assert!(all_hits.contains(id), "all-permissive missed {id}");
        }
        assert!(all_hits.contains(&buried.to_string()));
        assert!(all_hits.contains(&expired.to_string()));
    }

    #[tokio::test]
    async fn list_lifecycle_hidden_returns_superseded_expired_and_history() {
        let tmp = tempfile::tempdir().unwrap();
        let store = persistent_store(tmp.path()).await;
        let t = tenant("t");
        let mut ids = Vec::new();
        for _ in 0..5 {
            ids.push(
                store
                    .add(MemoryChunk::new(t.clone(), "payload", ChunkType::Doc))
                    .await
                    .unwrap(),
            );
        }

        let _ = store
            .supersede_chunk(
                &t,
                &ids[0],
                MemoryChunk::new(t.clone(), "v2", ChunkType::Doc),
            )
            .await
            .unwrap();
        store
            .update_lifecycle(
                &t,
                &ids[1],
                &LifecycleDelta {
                    status: Some(ChunkStatus::Expired),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update_lifecycle(
                &t,
                &ids[2],
                &LifecycleDelta {
                    tier: Some(MemoryTier::History),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let hidden_set: HashSet<_> = store
            .metadata()
            .list_lifecycle_hidden(&t)
            .unwrap()
            .into_iter()
            .collect();
        assert!(hidden_set.contains(&ids[0]));
        assert!(hidden_set.contains(&ids[1]));
        assert!(hidden_set.contains(&ids[2]));
        assert!(!hidden_set.contains(&ids[3]));
        assert!(!hidden_set.contains(&ids[4]));
    }

    #[tokio::test]
    async fn lifecycle_overlay_defaults_updates_and_deleted_hiding() {
        // Default trait impl on MemoryStore returns LongTerm / 0.
        let mem: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let t = tenant("t");
        let mem_id = mem
            .add(MemoryChunk::new(t.clone(), "hi", ChunkType::Doc))
            .await
            .unwrap();
        let mem_resolved = mem.get_with_lifecycle(&t, &mem_id).await.unwrap().unwrap();
        assert_eq!(mem_resolved.lifecycle.tier, MemoryTier::LongTerm);
        assert_eq!(mem_resolved.lifecycle.lifecycle_updated_at_ms, 0);

        // PersistentStore overlay update + deleted hiding.
        let tmp = tempfile::tempdir().unwrap();
        let store = persistent_store(tmp.path()).await;
        let id = store
            .add(MemoryChunk::new(t.clone(), "hello", ChunkType::Doc))
            .await
            .unwrap();
        store
            .update_lifecycle(
                &t,
                &id,
                &LifecycleDelta {
                    tier: Some(MemoryTier::Working),
                    lifecycle_updated_at_ms: Some(1_700_000_000_000),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let resolved = store.get_with_lifecycle(&t, &id).await.unwrap().unwrap();
        assert_eq!(resolved.chunk.text, "hello");
        assert_eq!(resolved.lifecycle.tier, MemoryTier::Working);
        assert_eq!(resolved.status, ChunkStatus::Final);

        store.metadata().mark_deleted(&t, &id).unwrap();
        assert!(
            store.get_with_lifecycle(&t, &id).await.unwrap().is_none(),
            "Deleted chunk must not surface through get_with_lifecycle"
        );
    }

    #[tokio::test]
    async fn supersede_chunk_atomicity_handler_parity_and_long_chains() {
        // Store atomic supersede + 70-hop acyclic chain past old 64-hop bound.
        let tmp = tempfile::tempdir().unwrap();
        let store = persistent_store(tmp.path()).await;
        let t = tenant("t");
        let head0 = store
            .add(MemoryChunk::new(t.clone(), "v0", ChunkType::Doc))
            .await
            .unwrap();
        let head1 = store
            .supersede_chunk(
                &t,
                &head0,
                MemoryChunk::new(t.clone(), "v1", ChunkType::Doc),
            )
            .await
            .unwrap();
        assert_ne!(head1, head0);

        let old_res = store.get_with_lifecycle(&t, &head0).await.unwrap().unwrap();
        assert_eq!(old_res.status, ChunkStatus::Superseded);
        assert_eq!(old_res.lifecycle.superseded_by.as_ref(), Some(&head1));
        let new_res = store.get_with_lifecycle(&t, &head1).await.unwrap().unwrap();
        assert_eq!(new_res.chunk.text, "v1");
        assert_eq!(new_res.status, ChunkStatus::Final);
        assert_eq!(new_res.lifecycle.supersedes.as_ref(), Some(&head0));

        let mut current = head1.clone();
        for i in 2..=70usize {
            current = store
                .supersede_chunk(
                    &t,
                    &current,
                    MemoryChunk::new(t.clone(), format!("v{i}"), ChunkType::Doc),
                )
                .await
                .unwrap_or_else(|e| panic!("hop {i} failed: {e}"));
        }
        assert_eq!(
            store
                .get_with_lifecycle(&t, &current)
                .await
                .unwrap()
                .unwrap()
                .status,
            ChunkStatus::Final
        );
        assert_eq!(
            store
                .get_with_lifecycle(&t, &head0)
                .await
                .unwrap()
                .unwrap()
                .lifecycle
                .superseded_by
                .as_ref(),
            Some(&head1)
        );

        // Handler `memory.supersede` produces the same overlay.
        let (server, _tmp2) = test_server().await;
        let old_id = add_chunk(&server, "t", "v1").await;
        let sup = call_tool(
            &server,
            "memory.supersede",
            json!({
                "tenant_id": "t",
                "old_chunk_id": old_id.to_string(),
                "new_text": "v2",
                "type": "doc"
            }),
        )
        .await;
        let new_id = parse_result_text(&sup)["new_chunk_id"]
            .as_str()
            .expect("new_chunk_id")
            .to_string();
        let resolved = server
            .store()
            .get_with_lifecycle(&tenant("t"), &old_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.status, ChunkStatus::Superseded);
        assert_eq!(
            resolved.lifecycle.superseded_by.unwrap().to_string(),
            new_id
        );
    }

    #[tokio::test]
    async fn supersede_chunk_rejects_cycles_double_supersede_missing_and_tenant_mismatch() {
        // 1. Missing old_id at store layer rejects without orphaning.
        let tmp = tempfile::tempdir().unwrap();
        let store = persistent_store(tmp.path()).await;
        let t_missing = tenant("t_missing");
        let err = store
            .supersede_chunk(
                &t_missing,
                &ChunkId::new(),
                MemoryChunk::new(t_missing.clone(), "replacement", ChunkType::Doc),
            )
            .await
            .expect_err("missing old_id must fail");
        assert!(format!("{err}").contains("not found"), "{err}");
        assert_eq!(store.metadata().list(&t_missing, 100, 0).unwrap().len(), 0);

        // 2. Missing old_id at handler layer returns actionable error.
        let (server, _tmp_srv) = test_server().await;
        let resp = call_tool(
            &server,
            "memory.supersede",
            json!({
                "tenant_id": "t",
                "old_chunk_id": ChunkId::new().to_string(),
                "new_text": "v2",
                "type": "doc"
            }),
        )
        .await;
        let msg = parse_error(&resp).map(|(_, m)| m).unwrap_or_default();
        assert!(
            msg.contains("old_chunk_id")
                || msg.contains("not found")
                || msg.to_lowercase().contains("old chunk"),
            "unexpected error: {msg}"
        );

        // 3. Tenant mismatch rejects without writing orphan under t2.
        let t1 = tenant("t1");
        let t2 = tenant("t2");
        let old = store
            .add(MemoryChunk::new(t1.clone(), "A", ChunkType::Doc))
            .await
            .unwrap();
        let err = store
            .supersede_chunk(&t1, &old, MemoryChunk::new(t2.clone(), "B", ChunkType::Doc))
            .await
            .expect_err("tenant mismatch must be rejected");
        assert!(format!("{err}").contains("does not match"), "{err}");
        assert_eq!(store.metadata().list(&t2, 100, 0).unwrap().len(), 0);

        // 4. Double supersede on the same old_id rejects without forking or orphaning.
        let t_dbl = tenant("t_double");
        let a = store
            .add(MemoryChunk::new(t_dbl.clone(), "A", ChunkType::Doc))
            .await
            .unwrap();
        let b = store
            .supersede_chunk(
                &t_dbl,
                &a,
                MemoryChunk::new(t_dbl.clone(), "B", ChunkType::Doc),
            )
            .await
            .unwrap();
        let err = store
            .supersede_chunk(
                &t_dbl,
                &a,
                MemoryChunk::new(t_dbl.clone(), "B-prime", ChunkType::Doc),
            )
            .await
            .expect_err("double supersede must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("not current head") || msg.contains("already superseded"),
            "{msg}"
        );
        assert_eq!(
            store
                .get_with_lifecycle(&t_dbl, &a)
                .await
                .unwrap()
                .unwrap()
                .lifecycle
                .superseded_by
                .as_ref(),
            Some(&b)
        );
        assert_eq!(store.metadata().list(&t_dbl, 100, 0).unwrap().len(), 2);

        // 5. Forged direct cycle A -> B -> A and non-start mid-chain cycle A -> B -> C -> B.
        let t_cyc = tenant("t_cycle");
        let ca = store
            .add(MemoryChunk::new(t_cyc.clone(), "A", ChunkType::Doc))
            .await
            .unwrap();
        let cb = store
            .add(MemoryChunk::new(t_cyc.clone(), "B", ChunkType::Doc))
            .await
            .unwrap();
        store
            .update_lifecycle(
                &t_cyc,
                &ca,
                &LifecycleDelta {
                    superseded_by: Some(cb.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .update_lifecycle(
                &t_cyc,
                &cb,
                &LifecycleDelta {
                    superseded_by: Some(ca.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let err = store
            .supersede_chunk(
                &t_cyc,
                &ca,
                MemoryChunk::new(t_cyc.clone(), "C", ChunkType::Doc),
            )
            .await
            .expect_err("A->B->A cycle must fail");
        assert!(
            format!("{err}").contains("supersession cycle detected"),
            "{err}"
        );

        let t_mid = tenant("t_mid_cycle");
        let ma = store
            .add(MemoryChunk::new(t_mid.clone(), "A", ChunkType::Doc))
            .await
            .unwrap();
        let mb = store
            .add(MemoryChunk::new(t_mid.clone(), "B", ChunkType::Doc))
            .await
            .unwrap();
        let mc = store
            .add(MemoryChunk::new(t_mid.clone(), "C", ChunkType::Doc))
            .await
            .unwrap();
        for (src, dst) in [(&ma, &mb), (&mb, &mc), (&mc, &mb)] {
            store
                .update_lifecycle(
                    &t_mid,
                    src,
                    &LifecycleDelta {
                        superseded_by: Some(dst.clone()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        let err = store
            .supersede_chunk(
                &t_mid,
                &ma,
                MemoryChunk::new(t_mid.clone(), "D", ChunkType::Doc),
            )
            .await
            .expect_err("A->B->C->B mid-chain cycle must fail");
        assert!(
            format!("{err}").contains("supersession cycle detected"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn memory_get_visibility_hidden_reason_opt_in_and_missing() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent store");
        let t = tenant("t");
        let id = ps
            .add(MemoryChunk::new(t.clone(), "v1", ChunkType::Doc))
            .await
            .unwrap();
        ps.supersede_chunk(&t, &id, MemoryChunk::new(t.clone(), "v2", ChunkType::Doc))
            .await
            .unwrap();

        // Hidden by default, payload omitted, hidden_reason="superseded".
        let hidden = parse_result_text(
            &call_tool(
                &server,
                "memory.get",
                json!({ "tenant_id": "t", "chunk_id": id.to_string() }),
            )
            .await,
        );
        assert_eq!(hidden["hidden"].as_bool(), Some(true));
        assert_eq!(hidden["status"].as_str(), Some("superseded"));
        assert_eq!(hidden["hidden_reason"].as_str(), Some("superseded"));
        assert!(hidden["chunk"].is_null());

        // Opt-in surfaces full payload.
        let shown = parse_result_text(
            &call_tool(
                &server,
                "memory.get",
                json!({
                    "tenant_id": "t",
                    "chunk_id": id.to_string(),
                    "include_superseded": true,
                }),
            )
            .await,
        );
        assert_eq!(shown["found"].as_bool(), Some(true));
        assert!(!shown["hidden"].as_bool().unwrap_or(false));
        assert_eq!(shown["chunk"]["text"].as_str(), Some("v1"));
        assert_eq!(shown["status"].as_str(), Some("superseded"));

        // Absent chunk reports found=false.
        let missing = parse_result_text(
            &call_tool(
                &server,
                "memory.get",
                json!({ "tenant_id": "t", "chunk_id": ChunkId::new().to_string() }),
            )
            .await,
        );
        assert_eq!(missing["found"].as_bool(), Some(false));
    }
}

mod expiry_and_history {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use memd::compaction::{CompactionConfig, CompactionRunner, ExpirySweep, HistoryPromotion};
    use memd::embeddings::MockEmbedder;
    use memd::store::dense::{DenseSearchConfig, DenseSearcher};
    use memd::store::metadata::MetadataStore;
    use memd::store::Store;
    use memd::types::{ChunkId, ChunkStatus, ChunkType, LifecycleDelta, MemoryChunk, MemoryTier};
    use serde_json::json;

    use crate::common::*;

    fn current_time_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time after unix epoch")
            .as_millis() as i64
    }

    #[tokio::test]
    async fn temporal_overlay_add_and_lazy_expiry_hiding() {
        let (server, _tmp) = test_server().await;
        let t = tenant("t");

        // Explicit temporal overlay fields persist; omitted fields stay None.
        let with_fields = call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "t",
                "text": "sprint note",
                "type": "doc",
                "expires_at_ms": 1_900_000_000_000_i64,
                "review_after_ms": 1_800_000_000_000_i64,
            }),
        )
        .await;
        let id_with = ChunkId::parse(
            parse_result_text(&with_fields)["chunk_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let resolved = server
            .store()
            .get_with_lifecycle(&t, &id_with)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.lifecycle.expires_at_ms, Some(1_900_000_000_000));
        assert_eq!(resolved.lifecycle.review_after_ms, Some(1_800_000_000_000));

        let plain_id = add_chunk(&server, "t", "fresh plain note").await;
        let resolved_plain = server
            .store()
            .get_with_lifecycle(&t, &plain_id)
            .await
            .unwrap()
            .unwrap();
        assert!(resolved_plain.lifecycle.expires_at_ms.is_none());
        assert!(resolved_plain.lifecycle.review_after_ms.is_none());

        // Past expiry hidden before sweep; future expiry remains visible.
        let _expired = add_with_expiry(&server, "t", "expiring note", 1_i64).await;
        let future_id = add_with_expiry(
            &server,
            "t",
            "future deadline note",
            current_time_ms() + 86_400_000,
        )
        .await;

        let default_results = parse_result_text(
            &call_tool(
                &server,
                "memory.search",
                json!({ "tenant_id": "t", "query": "note", "k": 10 }),
            )
            .await,
        )["results"]
            .as_array()
            .unwrap()
            .clone();
        let ids: Vec<&str> = default_results
            .iter()
            .filter_map(|r| r["chunk_id"].as_str())
            .collect();
        assert!(ids.contains(&plain_id.to_string().as_str()));
        assert!(ids.contains(&future_id.to_string().as_str()));
        assert!(default_results
            .iter()
            .all(|r| !r["text"].as_str().unwrap_or("").contains("expiring")));

        let opt_in = parse_result_text(
            &call_tool(
                &server,
                "memory.search",
                json!({
                    "tenant_id": "t",
                    "query": "note",
                    "k": 10,
                    "include_expired": true
                }),
            )
            .await,
        )["results"]
            .as_array()
            .unwrap()
            .clone();
        assert!(opt_in
            .iter()
            .any(|r| r["text"].as_str().unwrap_or("").contains("expiring")));
    }

    #[tokio::test]
    async fn expiry_sweep_idempotency_and_guarded_update_races() {
        let (server, _tmp) = test_server().await;
        let t = tenant("t");

        let stale1 = add_with_expiry(&server, "t", "stale 1", 1_i64).await;
        let _stale2 = add_with_expiry(&server, "t", "stale 2", 1_i64).await;
        assert_eq!(
            server
                .store()
                .get_with_lifecycle(&t, &stale1)
                .await
                .unwrap()
                .unwrap()
                .status,
            ChunkStatus::Final
        );

        let sweep = ExpirySweep::new();
        assert_eq!(
            sweep
                .run(server.store().metadata(), &t)
                .unwrap()
                .expired_count,
            2
        );
        let resolved = server
            .store()
            .get_with_lifecycle(&t, &stale1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.status, ChunkStatus::Expired);
        assert!(resolved.lifecycle.lifecycle_updated_at_ms > 0);

        // Consecutive sweep is idempotent.
        assert_eq!(
            sweep
                .run(server.store().metadata(), &t)
                .unwrap()
                .expired_count,
            0
        );

        // Guarded mark_expired_if_final rejects non-Final, cleared-expiry, and future-extended rows.
        let now = 10_000_i64;
        let raced_sup = add_with_expiry(&server, "t", "raced sup", 1_i64).await;
        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &raced_sup,
                &LifecycleDelta {
                    status: Some(ChunkStatus::Superseded),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!server
            .store()
            .metadata()
            .mark_expired_if_final(&t, &raced_sup, now)
            .unwrap());
        assert_eq!(
            server
                .store()
                .get_with_lifecycle(&t, &raced_sup)
                .await
                .unwrap()
                .unwrap()
                .status,
            ChunkStatus::Superseded
        );

        let raced_cleared = add_with_expiry(&server, "t", "raced cleared", 1_i64).await;
        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &raced_cleared,
                &LifecycleDelta {
                    expires_at_ms: Some(None),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!server
            .store()
            .metadata()
            .mark_expired_if_final(&t, &raced_cleared, now)
            .unwrap());

        let raced_future = add_with_expiry(&server, "t", "raced future", 1_i64).await;
        let future = current_time_ms() + 86_400_000;
        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &raced_future,
                &LifecycleDelta {
                    expires_at_ms: Some(Some(future)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!server
            .store()
            .metadata()
            .mark_expired_if_final(&t, &raced_future, now)
            .unwrap());
    }

    #[tokio::test]
    async fn history_promotion_clock_idempotency_expired_rows_and_guards() {
        let (server, _tmp) = test_server().await;
        let t = tenant("t");
        let now = current_time_ms();
        let old = now - 31 * 86_400_000;
        let promo = HistoryPromotion::new(30 * 86_400_000);

        // Freshly superseded row is NOT promoted; once backdated past threshold it IS promoted.
        let sup_id = add_chunk(&server, "t", "active-history").await;
        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &sup_id,
                &LifecycleDelta {
                    status: Some(ChunkStatus::Superseded),
                    lifecycle_updated_at_ms: Some(now),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            promo
                .run(server.store().metadata(), &t)
                .unwrap()
                .promoted_count,
            0
        );

        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &sup_id,
                &LifecycleDelta {
                    lifecycle_updated_at_ms: Some(old),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            promo
                .run(server.store().metadata(), &t)
                .unwrap()
                .promoted_count,
            1
        );
        assert_eq!(
            server
                .store()
                .get_with_lifecycle(&t, &sup_id)
                .await
                .unwrap()
                .unwrap()
                .lifecycle
                .tier,
            MemoryTier::History
        );
        // Second consecutive run is a no-op.
        assert_eq!(
            promo
                .run(server.store().metadata(), &t)
                .unwrap()
                .promoted_count,
            0
        );

        // Long-stale Expired rows are also demoted to History.
        let exp_id = add_chunk(&server, "t", "long-expired").await;
        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &exp_id,
                &LifecycleDelta {
                    status: Some(ChunkStatus::Expired),
                    lifecycle_updated_at_ms: Some(now - 365 * 86_400_000),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            promo
                .run(server.store().metadata(), &t)
                .unwrap()
                .promoted_count,
            1
        );
        assert_eq!(
            server
                .store()
                .get_with_lifecycle(&t, &exp_id)
                .await
                .unwrap()
                .unwrap()
                .lifecycle
                .tier,
            MemoryTier::History
        );

        // Guarded promote_to_history_if_stale rejects freshly refreshed rows and Final rows.
        let cutoff = now - 30 * 86_400_000;
        let refreshed = add_chunk(&server, "t", "raced-history").await;
        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &refreshed,
                &LifecycleDelta {
                    status: Some(ChunkStatus::Superseded),
                    lifecycle_updated_at_ms: Some(now),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!server
            .store()
            .metadata()
            .promote_to_history_if_stale(&t, &refreshed, cutoff, now)
            .unwrap());
        assert_ne!(
            server
                .store()
                .get_with_lifecycle(&t, &refreshed)
                .await
                .unwrap()
                .unwrap()
                .lifecycle
                .tier,
            MemoryTier::History
        );

        let final_old = add_chunk(&server, "t", "still-active").await;
        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &final_old,
                &LifecycleDelta {
                    lifecycle_updated_at_ms: Some(now - 365 * 86_400_000),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!server
            .store()
            .metadata()
            .promote_to_history_if_stale(&t, &final_old, cutoff, now)
            .unwrap());
        assert_eq!(
            server
                .store()
                .get_with_lifecycle(&t, &final_old)
                .await
                .unwrap()
                .unwrap()
                .status,
            ChunkStatus::Final
        );
    }

    #[tokio::test]
    async fn compaction_runner_sweeps_enabled_and_disabled() {
        for enabled in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let store = persistent_store(tmp.path()).await;
            let t = tenant("t");

            let expiring = store
                .add(MemoryChunk::new(t.clone(), "expiring", ChunkType::Doc))
                .await
                .unwrap();
            store
                .metadata()
                .update_lifecycle(
                    &t,
                    &expiring,
                    &LifecycleDelta {
                        expires_at_ms: Some(Some(1_i64)),
                        ..Default::default()
                    },
                )
                .unwrap();
            let old_superseded = store
                .add(MemoryChunk::new(
                    t.clone(),
                    "old superseded",
                    ChunkType::Doc,
                ))
                .await
                .unwrap();
            store
                .metadata()
                .update_lifecycle(
                    &t,
                    &old_superseded,
                    &LifecycleDelta {
                        status: Some(ChunkStatus::Superseded),
                        lifecycle_updated_at_ms: Some(current_time_ms() - 365 * 86_400_000),
                        ..Default::default()
                    },
                )
                .unwrap();

            let cfg = if enabled {
                CompactionConfig::default()
            } else {
                CompactionConfig {
                    expiry_sweep_enabled: false,
                    history_promotion_enabled: false,
                    ..Default::default()
                }
            };
            let runner = CompactionRunner::new(cfg);
            let dense = DenseSearcher::with_embedder(
                Arc::new(MockEmbedder::new()),
                DenseSearchConfig {
                    persist: false,
                    ..Default::default()
                },
            );
            let res = runner
                .run_compaction(&t, store.metadata(), &dense, None)
                .unwrap();

            if enabled {
                assert_eq!(res.expired_count, 1);
                assert_eq!(res.promoted_count, 1);
                assert_eq!(
                    store
                        .get_with_lifecycle(&t, &expiring)
                        .await
                        .unwrap()
                        .unwrap()
                        .status,
                    ChunkStatus::Expired
                );
                assert_eq!(
                    store
                        .get_with_lifecycle(&t, &old_superseded)
                        .await
                        .unwrap()
                        .unwrap()
                        .lifecycle
                        .tier,
                    MemoryTier::History
                );
            } else {
                assert_eq!(res.expired_count, 0);
                assert_eq!(res.promoted_count, 0);
                assert_eq!(
                    store
                        .get_with_lifecycle(&t, &expiring)
                        .await
                        .unwrap()
                        .unwrap()
                        .status,
                    ChunkStatus::Final
                );
            }
        }
    }

    #[tokio::test]
    async fn memory_set_expiry_mutations_hiding_and_rejections() {
        let (server, _tmp) = test_server().await;
        let t = tenant("t");

        // Set both fields -> clear expires_at_ms with null while leaving review_after_ms intact.
        let id = add_chunk(&server, "t", "needs expiry").await;
        let set_resp = call_tool(
            &server,
            "memory.set_expiry",
            json!({
                "tenant_id": "t",
                "chunk_id": id.to_string(),
                "expires_at_ms": 1_900_000_000_000_i64,
                "review_after_ms": 1_800_000_000_000_i64,
            }),
        )
        .await;
        assert_eq!(parse_result_text(&set_resp)["updated"], true);
        let r = server
            .store()
            .get_with_lifecycle(&t, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.lifecycle.expires_at_ms, Some(1_900_000_000_000));
        assert_eq!(r.lifecycle.review_after_ms, Some(1_800_000_000_000));

        call_tool(
            &server,
            "memory.set_expiry",
            json!({
                "tenant_id": "t",
                "chunk_id": id.to_string(),
                "expires_at_ms": null,
            }),
        )
        .await;
        let r = server
            .store()
            .get_with_lifecycle(&t, &id)
            .await
            .unwrap()
            .unwrap();
        assert!(r.lifecycle.expires_at_ms.is_none());
        assert_eq!(r.lifecycle.review_after_ms, Some(1_800_000_000_000));

        // Setting past expires_at_ms makes chunk invisible to default search.
        let sunset = add_chunk(&server, "t", "sunset token").await;
        call_tool(
            &server,
            "memory.set_expiry",
            json!({
                "tenant_id": "t",
                "chunk_id": sunset.to_string(),
                "expires_at_ms": 1_i64,
            }),
        )
        .await;
        let search_res = parse_result_text(
            &call_tool(
                &server,
                "memory.search",
                json!({ "tenant_id": "t", "query": "sunset", "k": 10 }),
            )
            .await,
        )["results"]
            .as_array()
            .unwrap()
            .clone();
        assert!(search_res
            .iter()
            .all(|row| !row["text"].as_str().unwrap_or("").contains("sunset token")));

        // Negative cases: empty payload, unknown chunk, deleted chunk, cross-tenant, store update_if_exists.
        assert!(parse_error(
            &call_tool(
                &server,
                "memory.set_expiry",
                json!({ "tenant_id": "t", "chunk_id": id.to_string() }),
            )
            .await
        )
        .is_some());

        assert!(parse_error(
            &call_tool(
                &server,
                "memory.set_expiry",
                json!({
                    "tenant_id": "t",
                    "chunk_id": ChunkId::new().to_string(),
                    "expires_at_ms": 1_900_000_000_000_i64,
                }),
            )
            .await
        )
        .is_some());

        let doomed = add_chunk(&server, "t", "doomed").await;
        server
            .store()
            .metadata()
            .update_lifecycle(
                &t,
                &doomed,
                &LifecycleDelta {
                    status: Some(ChunkStatus::Deleted),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(parse_error(
            &call_tool(
                &server,
                "memory.set_expiry",
                json!({
                    "tenant_id": "t",
                    "chunk_id": doomed.to_string(),
                    "expires_at_ms": 1_900_000_000_000_i64,
                }),
            )
            .await
        )
        .is_some());

        let owner_id = add_chunk(&server, "owner", "private").await;
        assert!(parse_error(
            &call_tool(
                &server,
                "memory.set_expiry",
                json!({
                    "tenant_id": "stranger",
                    "chunk_id": owner_id.to_string(),
                    "expires_at_ms": 1_900_000_000_000_i64,
                }),
            )
            .await
        )
        .is_some());

        assert!(
            !server
                .store()
                .update_lifecycle_if_exists(
                    &t,
                    &ChunkId::new(),
                    &LifecycleDelta {
                        expires_at_ms: Some(Some(1_i64)),
                        ..Default::default()
                    },
                )
                .await
                .unwrap(),
            "nonexistent row must report updated=false"
        );
    }

    #[tokio::test]
    async fn memory_add_batch_temporal_fields_usage_events_and_atomic_validation() {
        let (server, _tmp) = test_server().await;
        let t_abort = tenant("t_abort");

        // Validation failure leaves 0 partial writes AND 0 add usage events.
        let abort = call_tool(
            &server,
            "memory.add_batch",
            json!({
                "tenant_id": "t_abort",
                "chunks": [
                    {
                        "text": "Validation: first batch chunk is a concrete admitted outcome.\nAgent action: ensure an abort never logs this as admitted.",
                        "type": "summary",
                        "tags": ["kind:progress"],
                        "expires_at_ms": 1_900_000_000_000_i64
                    },
                    { "text": "second", "type": "summary", "episode_id": "bad id with spaces" }
                ]
            }),
        )
        .await;
        assert!(parse_error(&abort).is_some());
        assert_eq!(
            server
                .store()
                .list_chunks(&t_abort, 1024, 0)
                .await
                .unwrap()
                .len(),
            0
        );
        let aborted_events = server
            .store()
            .metadata()
            .usage_events_since(0, Some("t_abort"), None)
            .unwrap()
            .into_iter()
            .filter(|e| e.op == "add")
            .count();
        assert_eq!(aborted_events, 0);

        // Valid batch with doc chunks persists per-chunk temporal overlay fields.
        let temporal = call_tool(
            &server,
            "memory.add_batch",
            json!({
                "tenant_id": "t_temporal",
                "chunks": [
                    { "text": "with expiry", "type": "doc", "expires_at_ms": 1_900_000_000_000_i64 },
                    { "text": "plain",       "type": "doc" }
                ]
            }),
        )
        .await;
        let temporal_ids: Vec<ChunkId> = parse_result_text(&temporal)["chunk_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| ChunkId::parse(v.as_str().unwrap()).unwrap())
            .collect();
        assert_eq!(temporal_ids.len(), 2);

        let t_temporal = tenant("t_temporal");
        let ra = server
            .store()
            .get_with_lifecycle(&t_temporal, &temporal_ids[0])
            .await
            .unwrap()
            .unwrap();
        let rb = server
            .store()
            .get_with_lifecycle(&t_temporal, &temporal_ids[1])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ra.lifecycle.expires_at_ms, Some(1_900_000_000_000));
        assert!(ra.lifecycle.review_after_ms.is_none());
        assert!(rb.lifecycle.expires_at_ms.is_none());
        assert!(rb.lifecycle.review_after_ms.is_none());

        // Valid batch emits one admitted usage event per written chunk.
        let ok = call_tool(
            &server,
            "memory.add_batch",
            json!({
                "tenant_id": "t_ok",
                "project_id": "p",
                "chunks": [
                    {
                        "text": "Validation: batch ledger chunk one records a concrete admitted outcome.\nAgent action: verify report growth counts batch adds.",
                        "type": "summary",
                        "tags": ["kind:progress"]
                    },
                    {
                        "text": "Validation: batch ledger chunk two records a concrete admitted outcome.\nAgent action: verify report growth counts batch adds.",
                        "type": "summary",
                        "tags": ["kind:progress"]
                    }
                ]
            }),
        )
        .await;
        assert_eq!(
            parse_result_text(&ok)["chunk_ids"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let events = server
            .store()
            .metadata()
            .usage_events_since(0, Some("t_ok"), None)
            .unwrap();
        assert_eq!(events.iter().filter(|e| e.op == "add").count(), 2);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.op == "add" && e.outcome == "admitted")
                .count(),
            2
        );
    }
}

mod fuzzy_dedup {
    use memd::store::metadata::MetadataStore;
    use memd::store::Store;
    use memd::types::{ChunkId, ChunkStatus, ChunkType};
    use serde_json::json;

    use crate::common::*;

    #[tokio::test]
    async fn canonical_text_persistence_code_case_lifecycle_split_and_multi_tenant() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent");

        // 1. Plain inserts canonicalise and collapse whitespace/case variation.
        let _id1 = add_chunk(&server, "t_canon", "Release freeze begins Thursday.").await;
        let _id2 = add_chunk(&server, "t_canon", "release  freeze\tbegins THURSDAY.").await;
        let matches = ps
            .metadata()
            .list_by_canonical_text(&tenant("t_canon"), None, "release freeze begins thursday.")
            .unwrap();
        assert_eq!(matches.len(), 2);

        let plain = add_chunk(&server, "t_canon", "  Hello   World\n").await;
        assert_eq!(
            ps.metadata()
                .get(&tenant("t_canon"), &plain)
                .unwrap()
                .unwrap()
                .canonical_text
                .as_deref(),
            Some("hello world")
        );

        // 2. Batch persists canonical_text per row.
        let batch_r = call_tool(
            &server,
            "memory.add_batch",
            json!({
                "tenant_id": "t_canon_batch",
                "chunks": [
                    { "text": "Alpha BETA Gamma", "type": "doc" },
                    { "text": "  spaces  collapsed  ", "type": "doc" },
                    { "text": "Mixed CASE input", "type": "doc" },
                ],
            }),
        )
        .await;
        let batch_ids: Vec<String> = parse_result_text(&batch_r)["chunk_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        for (id_str, want) in
            batch_ids
                .iter()
                .zip(["alpha beta gamma", "spaces collapsed", "mixed case input"])
        {
            let id = ChunkId::parse(id_str).unwrap();
            assert_eq!(
                ps.metadata()
                    .get(&tenant("t_canon_batch"), &id)
                    .unwrap()
                    .unwrap()
                    .canonical_text
                    .as_deref(),
                Some(want)
            );
        }

        // 3. Code chunk preserves case in canonical_text.
        let code_r = call_tool(
            &server,
            "memory.add",
            json!({ "tenant_id": "t_canon", "text": "  fn   Foo()\n", "type": "code" }),
        )
        .await;
        let code_id =
            ChunkId::parse(parse_result_text(&code_r)["chunk_id"].as_str().unwrap()).unwrap();
        assert_eq!(
            ps.metadata()
                .get(&tenant("t_canon"), &code_id)
                .unwrap()
                .unwrap()
                .canonical_text
                .as_deref(),
            Some("fn Foo()")
        );

        // 4. Short lifecycle add persists canonical_text and expires_at_ms consistently.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let life_id =
            add_with_expiry(&server, "t_canon", "  Hello   Lifecycle\n", now_ms + 60_000).await;
        let life_meta = ps
            .metadata()
            .get(&tenant("t_canon"), &life_id)
            .unwrap()
            .unwrap();
        assert_eq!(life_meta.canonical_text.as_deref(), Some("hello lifecycle"));
        assert_eq!(life_meta.lifecycle.expires_at_ms, Some(now_ms + 60_000));

        // 5. Long split doc through lifecycle path uses per-row canonical (never whole-doc canonical).
        let long_text = "Release freeze begins Thursday at noon PST. ".repeat(40);
        assert!(long_text.len() > 1500);
        let split_id = add_with_expiry(&server, "t_split", &long_text, now_ms + 3_600_000).await;
        let metas = ps
            .metadata()
            .list(&tenant("t_split"), usize::MAX, 0)
            .unwrap();
        assert!(metas.len() > 1, "test input must trigger split_for_add");
        let full_canonical = long_text
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(metas.iter().any(|m| m.chunk_id == split_id));
        for m in &metas {
            let c = m.canonical_text.as_deref().unwrap_or("");
            assert!(!c.is_empty());
            assert_ne!(c, full_canonical);
        }

        // 6. Multiple tenants keep independent canonical_text despite matching (segment_id, ordinal).
        let mut ids_a = Vec::new();
        let mut ids_b = Vec::new();
        for text in ["Apple Pie", "Banana Bread", "Cherry Cobbler"] {
            ids_a.push(add_chunk(&server, "tenant_a", text).await);
        }
        for text in ["Date Loaf", "Eggnog", "Fig Cake"] {
            ids_b.push(add_chunk(&server, "tenant_b", text).await);
        }
        for (id, want) in ids_a
            .iter()
            .zip(["apple pie", "banana bread", "cherry cobbler"])
        {
            assert_eq!(
                ps.metadata()
                    .get(&tenant("tenant_a"), id)
                    .unwrap()
                    .unwrap()
                    .canonical_text
                    .as_deref(),
                Some(want)
            );
        }
        for (id, want) in ids_b.iter().zip(["date loaf", "eggnog", "fig cake"]) {
            assert_eq!(
                ps.metadata()
                    .get(&tenant("tenant_b"), id)
                    .unwrap()
                    .unwrap()
                    .canonical_text
                    .as_deref(),
                Some(want)
            );
        }
    }

    #[tokio::test]
    async fn default_exact_content_dedupe_single_batch_scoping_and_split_arity() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent");

        // 1. Single exact duplicate reuses existing row.
        let first = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_single",
                    "project_id": "p1",
                    "text": "Default exact content hash sentinel.",
                    "type": "doc",
                }),
            )
            .await,
        );
        let first_id = first["chunk_id"].as_str().unwrap();
        let second = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_single",
                    "project_id": "p1",
                    "text": "Default exact content hash sentinel.",
                    "type": "doc",
                }),
            )
            .await,
        );
        assert_eq!(second["chunk_id"].as_str(), Some(first_id));
        assert_eq!(
            second["dedupe_decision"].as_str(),
            Some("reused_existing_exact_content")
        );
        assert_eq!(second["deduped_existing_id"].as_str(), Some(first_id));
        let first_meta = ps
            .metadata()
            .get(&tenant("t_single"), &ChunkId::parse(first_id).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            ps.metadata()
                .list_live_by_content_hash(
                    &tenant("t_single"),
                    Some("p1"),
                    ChunkType::Doc,
                    &first_meta.hash,
                    10,
                )
                .unwrap()
                .len(),
            1
        );

        // 2. Scoped by project_id, chunk_type, and preserves new user tags.
        let text = "Scoped exact content hash sentinel.";
        let base_id = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({ "tenant_id": "t_scope", "project_id": "p1", "text": text, "type": "doc" }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();
        let other_proj = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({ "tenant_id": "t_scope", "project_id": "p2", "text": text, "type": "doc" }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();
        let other_kind = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({ "tenant_id": "t_scope", "project_id": "p1", "text": text, "type": "code" }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();
        let new_tag = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_scope",
                    "project_id": "p1",
                    "text": text,
                    "type": "doc",
                    "tags": ["kind:evidence"],
                }),
            )
            .await,
        );
        assert_ne!(base_id, other_proj);
        assert_ne!(base_id, other_kind);
        assert_ne!(base_id, new_tag["chunk_id"].as_str().unwrap());
        assert!(new_tag.get("dedupe_decision").is_none());

        // 3. Batch reuses existing and within-batch exact duplicates.
        let seed_id = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_batch",
                    "project_id": "p1",
                    "text": "batch default dedupe alpha",
                    "type": "doc",
                }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();
        let batch_body = parse_result_text(
            &call_tool(
                &server,
                "memory.add_batch",
                json!({
                    "tenant_id": "t_batch",
                    "chunks": [
                        { "project_id": "p1", "text": "batch default dedupe alpha", "type": "doc" },
                        { "project_id": "p1", "text": "batch default dedupe beta",  "type": "doc" },
                        { "project_id": "p1", "text": "batch default dedupe beta",  "type": "doc" }
                    ],
                }),
            )
            .await,
        );
        let ids: Vec<String> = batch_body["chunk_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], seed_id);
        assert_eq!(ids[1], ids[2]);
        let decisions: Vec<&str> = batch_body["dedupe_decisions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            decisions,
            vec![
                "reused_existing_exact_content",
                "inserted",
                "reused_existing_exact_content",
            ]
        );

        // 4. Split documents in add_batch return one primary ID per logical input in order.
        let split_body = parse_result_text(
            &call_tool(
                &server,
                "memory.add_batch",
                json!({
                    "tenant_id": "batch_split_arity",
                    "chunks": [
                        {
                            "project_id": "p1",
                            "text": "First batch document sentence for deterministic splitting. ".repeat(80),
                            "type": "doc",
                            "source": { "uri": "urn:test:batch-split:first" }
                        },
                        {
                            "project_id": "p1",
                            "text": "Second batch document sentence with distinct content. ".repeat(80),
                            "type": "doc",
                            "source": { "uri": "urn:test:batch-split:second" }
                        }
                    ],
                }),
            )
            .await,
        );
        let primary_ids: Vec<&str> = split_body["chunk_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(primary_ids.len(), 2);
        let live_rows: Vec<_> = ps
            .metadata()
            .list_recent_for_project(&tenant("batch_split_arity"), Some("p1"), 128)
            .unwrap()
            .into_iter()
            .filter(|row| row.status == ChunkStatus::Final)
            .collect();
        for (primary_id, expected_source) in primary_ids
            .iter()
            .zip(["urn:test:batch-split:first", "urn:test:batch-split:second"])
        {
            let primary_row = live_rows
                .iter()
                .find(|row| row.chunk_id.to_string() == *primary_id)
                .expect("primary row");
            assert_eq!(primary_row.source_uri.as_deref(), Some(expected_source));
            assert!(
                live_rows
                    .iter()
                    .filter(|row| row.source_uri.as_deref() == Some(expected_source))
                    .count()
                    > 1
            );
        }
    }

    #[tokio::test]
    async fn add_supersede_near_duplicates_exact_fuzzy_shorthand_and_scope() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent");

        // 1. Exact mode supersedes canonical match and links back-edge.
        let id1 = ChunkId::parse(
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add",
                    json!({
                        "tenant_id": "t_exact",
                        "project_id": "p1",
                        "text": "Release freeze begins Thursday.",
                        "type": "doc",
                    }),
                )
                .await,
            )["chunk_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let body2 = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_exact",
                    "project_id": "p1",
                    "text": "release freeze begins thursday.",
                    "type": "doc",
                    "supersede_near_duplicates": { "mode": "exact" },
                }),
            )
            .await,
        );
        let id2 = ChunkId::parse(body2["chunk_id"].as_str().unwrap()).unwrap();
        assert_ne!(id1, id2);
        assert_eq!(body2["superseded_ids"], json!([id1.to_string()]));
        let resolved1 = ps
            .get_with_lifecycle(&tenant("t_exact"), &id1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved1.status, ChunkStatus::Superseded);
        assert_eq!(resolved1.lifecycle.superseded_by.as_ref(), Some(&id2));

        // 2. Fuzzy mode catches paraphrase at threshold 0.80.
        call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "t_fuzzy",
                "project_id": "p1",
                "text": "Release freeze begins Thursday.",
                "type": "doc",
            }),
        )
        .await;
        let fuzzy_body = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_fuzzy",
                    "project_id": "p1",
                    "text": "Release freeze begins on Thursday.",
                    "type": "doc",
                    "supersede_near_duplicates": { "mode": "fuzzy", "threshold": 0.80 },
                }),
            )
            .await,
        );
        assert_eq!(fuzzy_body["superseded_ids"].as_array().unwrap().len(), 1);

        // 3. Shorthand `true` defaults to exact mode.
        call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "t_bool",
                "project_id": "p1",
                "text": "Release freeze begins Thursday.",
                "type": "doc",
            }),
        )
        .await;
        let bool_body = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_bool",
                    "project_id": "p1",
                    "text": "release freeze begins thursday.",
                    "type": "doc",
                    "supersede_near_duplicates": true,
                }),
            )
            .await,
        );
        assert_eq!(bool_body["superseded_ids"].as_array().unwrap().len(), 1);

        // 4. Absent dedup flag omits `superseded_ids`.
        call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "t_nodup",
                "project_id": "p1",
                "text": "Release freeze begins Thursday.",
                "type": "doc",
            }),
        )
        .await;
        let nodup_body = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_nodup",
                    "project_id": "p1",
                    "text": "release freeze begins thursday.",
                    "type": "doc",
                }),
            )
            .await,
        );
        assert!(nodup_body.get("superseded_ids").is_none());

        // 5. scope=project isolates projects; scope=tenant bridges across projects.
        call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "t_scope_mode",
                "project_id": "project_a",
                "text": "shared canonical text",
                "type": "doc",
            }),
        )
        .await;
        let proj_scoped = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_scope_mode",
                    "project_id": "project_b",
                    "text": "shared canonical text",
                    "type": "doc",
                    "supersede_near_duplicates": { "mode": "exact" },
                }),
            )
            .await,
        );
        assert!(proj_scoped["superseded_ids"].as_array().unwrap().is_empty());

        let id_a = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_tenant_mode",
                    "project_id": "project_a",
                    "text": "shared canonical text",
                    "type": "doc",
                }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();
        let tenant_scoped = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_tenant_mode",
                    "project_id": "project_b",
                    "text": "shared canonical text",
                    "type": "doc",
                    "supersede_near_duplicates": { "mode": "exact", "scope": "tenant" },
                }),
            )
            .await,
        );
        assert_eq!(tenant_scoped["superseded_ids"], json!([id_a]));
    }

    #[tokio::test]
    async fn add_dedup_preserves_lifecycle_overlay_and_skips_non_head_candidates() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent");

        // 1. Lifecycle overlay preserved on matched-dedup path.
        call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "t_overlay",
                "project_id": "p1",
                "text": "Release freeze begins Thursday.",
                "type": "doc",
            }),
        )
        .await;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let want_expires = now_ms + 60_000;
        let body = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_overlay",
                    "project_id": "p1",
                    "text": "release freeze begins thursday.",
                    "type": "doc",
                    "expires_at_ms": want_expires,
                    "supersede_near_duplicates": { "mode": "exact" },
                }),
            )
            .await,
        );
        let new_id = ChunkId::parse(body["chunk_id"].as_str().unwrap()).unwrap();
        let resolved = ps
            .get_with_lifecycle(&tenant("t_overlay"), &new_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.lifecycle.expires_at_ms, Some(want_expires));

        // 2. Head-only candidate filter: A -> B -> C preserves A->B edge.
        let id_a = ChunkId::parse(
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add",
                    json!({
                        "tenant_id": "t_chain",
                        "project_id": "p1",
                        "text": "Release freeze begins Thursday.",
                        "type": "doc",
                    }),
                )
                .await,
            )["chunk_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let id_b = ChunkId::parse(
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add",
                    json!({
                        "tenant_id": "t_chain",
                        "project_id": "p1",
                        "text": "release freeze begins thursday.",
                        "type": "doc",
                        "supersede_near_duplicates": { "mode": "exact" },
                    }),
                )
                .await,
            )["chunk_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let body_c = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t_chain",
                    "project_id": "p1",
                    "text": "RELEASE FREEZE BEGINS Thursday.",
                    "type": "doc",
                    "supersede_near_duplicates": { "mode": "exact" },
                }),
            )
            .await,
        );
        let id_c = ChunkId::parse(body_c["chunk_id"].as_str().unwrap()).unwrap();
        assert_eq!(body_c["superseded_ids"], json!([id_b.to_string()]));

        let resolved_a = ps
            .get_with_lifecycle(&tenant("t_chain"), &id_a)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved_a.status, ChunkStatus::Superseded);
        assert_eq!(resolved_a.lifecycle.superseded_by.as_ref(), Some(&id_b));

        let resolved_b = ps
            .get_with_lifecycle(&tenant("t_chain"), &id_b)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved_b.status, ChunkStatus::Superseded);
        assert_eq!(resolved_b.lifecycle.superseded_by.as_ref(), Some(&id_c));
    }

    #[tokio::test]
    async fn add_with_fuzzy_dedup_null_project_not_evicted_by_other_projects() {
        let (server, _tmp) = test_server().await;
        let id_old = add_chunk(&server, "t", "Release freeze begins Thursday.").await;

        for i in 0..130 {
            call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t",
                    "project_id": "noise",
                    "text": format!("noise chunk {i}"),
                    "type": "doc",
                }),
            )
            .await;
        }

        let body = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "t",
                    "text": "Release freeze begins on Thursday.",
                    "type": "doc",
                    "supersede_near_duplicates": { "mode": "fuzzy", "threshold": 0.80 },
                }),
            )
            .await,
        );
        assert_eq!(body["superseded_ids"], json!([id_old.to_string()]));

        let ps = server.store().as_persistent().expect("persistent");
        let resolved = ps
            .get_with_lifecycle(&tenant("t"), &id_old)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.status, ChunkStatus::Superseded);
    }

    #[tokio::test]
    async fn add_batch_supersede_near_duplicates_overlay_and_legacy_shape() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent");

        // 1. Legacy batch shape without dedup omits superseded_ids.
        let legacy = parse_result_text(
            &call_tool(
                &server,
                "memory.add_batch",
                json!({
                    "tenant_id": "t_legacy",
                    "chunks": [
                        { "text": "alpha", "type": "doc" },
                        { "text": "beta",  "type": "doc" },
                    ],
                }),
            )
            .await,
        );
        assert!(legacy["chunk_ids"].as_array().is_some());
        assert!(legacy.get("superseded_ids").is_none());

        // 2. Per-chunk supersede_near_duplicates returns parallel superseded_ids arrays.
        let seed = parse_result_text(
            &call_tool(
                &server,
                "memory.add_batch",
                json!({
                    "tenant_id": "t_per_chunk",
                    "chunks": [
                        { "text": "Release freeze begins Thursday.", "type": "doc", "project_id": "p1" },
                        { "text": "Migration approved by legal.",     "type": "doc", "project_id": "p1" },
                    ],
                }),
            )
            .await,
        );
        let seed_ids: Vec<String> = seed["chunk_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let body2 = parse_result_text(
            &call_tool(
                &server,
                "memory.add_batch",
                json!({
                    "tenant_id": "t_per_chunk",
                    "supersede_near_duplicates": { "mode": "exact" },
                    "chunks": [
                        { "text": "release freeze begins thursday.", "type": "doc", "project_id": "p1" },
                        { "text": "Brand new note.",                  "type": "doc", "project_id": "p1" },
                        { "text": "migration approved by legal.",     "type": "doc", "project_id": "p1" },
                    ],
                }),
            )
            .await,
        );
        assert_eq!(body2["chunk_ids"].as_array().unwrap().len(), 3);
        assert_eq!(
            body2["superseded_ids"],
            json!([[seed_ids[0]], [], [seed_ids[1]]])
        );
        let old_freeze = ps
            .get_with_lifecycle(
                &tenant("t_per_chunk"),
                &ChunkId::parse(&seed_ids[0]).unwrap(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old_freeze.status, ChunkStatus::Superseded);

        // 3. Batch dedup preserves per-chunk expires_at_ms across split replacement children.
        call_tool(
            &server,
            "memory.add_batch",
            json!({
                "tenant_id": "t_batch_overlay",
                "chunks": [{ "text": "Release freeze begins Thursday.", "type": "doc", "project_id": "p1" }],
            }),
        )
        .await;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let want_expires = now_ms + 60_000;
        let rep = parse_result_text(
            &call_tool(
                &server,
                "memory.add_batch",
                json!({
                    "tenant_id": "t_batch_overlay",
                    "supersede_near_duplicates": { "mode": "fuzzy", "threshold": 1e-6 },
                    "chunks": [{
                        "text": "Replacement release note with enough detail for deterministic splitting. ".repeat(80),
                        "type": "doc",
                        "project_id": "p1",
                        "expires_at_ms": want_expires,
                    }],
                }),
            )
            .await,
        );
        let new_id = ChunkId::parse(rep["chunk_ids"][0].as_str().unwrap()).unwrap();
        assert_eq!(
            ps.get_with_lifecycle(&tenant("t_batch_overlay"), &new_id)
                .await
                .unwrap()
                .unwrap()
                .lifecycle
                .expires_at_ms,
            Some(want_expires)
        );
        let live_rows: Vec<_> = ps
            .metadata()
            .list_recent_for_project(&tenant("t_batch_overlay"), Some("p1"), 128)
            .unwrap()
            .into_iter()
            .filter(|row| row.status == ChunkStatus::Final)
            .collect();
        assert!(live_rows.len() > 1, "replacement fixture should split");
        assert!(live_rows
            .iter()
            .all(|row| row.lifecycle.expires_at_ms == Some(want_expires)));
    }

    #[tokio::test]
    async fn find_near_duplicates_preview_exact_fuzzy_and_project_scope() {
        let (server, _tmp) = test_server().await;
        let ps = server.store().as_persistent().expect("persistent");

        let id_a = add_chunk(&server, "t_find", "Release freeze begins Thursday.").await;
        let _id_b = add_chunk(&server, "t_find", "Migration approved by legal.").await;

        // Exact match without mutating store.
        let exact_body = parse_result_text(
            &call_tool(
                &server,
                "memory.find_near_duplicates",
                json!({
                    "tenant_id": "t_find",
                    "text": "release freeze begins thursday.",
                    "type": "doc",
                }),
            )
            .await,
        );
        assert_eq!(exact_body["exact_matches"], json!([id_a.to_string()]));
        assert!(exact_body["fuzzy_matches"].as_array().unwrap().is_empty());
        let resolved = ps
            .get_with_lifecycle(&tenant("t_find"), &id_a)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolved.status, ChunkStatus::Final);
        assert!(resolved.lifecycle.superseded_by.is_none());

        // Fuzzy match returns similarity score in [0.80, 1.0].
        let fuzzy_body = parse_result_text(
            &call_tool(
                &server,
                "memory.find_near_duplicates",
                json!({
                    "tenant_id": "t_find",
                    "text": "Release freeze begins on Thursday.",
                    "type": "doc",
                    "fuzzy_threshold": 0.80,
                }),
            )
            .await,
        );
        let fuzzy = fuzzy_body["fuzzy_matches"].as_array().unwrap();
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(
            fuzzy[0]["chunk_id"].as_str(),
            Some(id_a.to_string().as_str())
        );
        let sim = fuzzy[0]["similarity"].as_f64().unwrap();
        assert!((0.80..=1.0).contains(&sim), "unexpected similarity {sim}");

        // Respects project scope.
        call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "t_find",
                "project_id": "other",
                "text": "shared text",
                "type": "doc",
            }),
        )
        .await;
        let scoped = parse_result_text(
            &call_tool(
                &server,
                "memory.find_near_duplicates",
                json!({
                    "tenant_id": "t_find",
                    "project_id": "scope_a",
                    "text": "shared text",
                    "type": "doc",
                }),
            )
            .await,
        );
        assert!(scoped["exact_matches"].as_array().unwrap().is_empty());
    }
}

mod write_preparation_contract {
    use memd::store::Store;
    use memd::types::{ChunkId, ChunkType};
    use serde_json::json;

    use crate::common::*;

    #[tokio::test]
    async fn single_batch_and_cli_writes_share_policy_tags_and_retention() {
        let (server, _tmp) = test_server().await;
        let decision_text =
            "Decision: use tenant-scoped cache keys. Rationale: global keys leak context.";

        let single_id = ChunkId::parse(
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add",
                    json!({
                        "tenant_id": "prepared_single",
                        "project_id": "p",
                        "text": decision_text,
                        "type": "decision",
                        "tags": ["kind:decision", "ctx:subsystem:cache"]
                    }),
                )
                .await,
            )["chunk_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let batch_id = ChunkId::parse(
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add_batch",
                    json!({
                        "tenant_id": "prepared_batch",
                        "chunks": [{
                            "project_id": "p",
                            "text": decision_text,
                            "type": "decision",
                            "tags": ["kind:decision", "ctx:subsystem:cache"]
                        }]
                    }),
                )
                .await,
            )["chunk_ids"][0]
                .as_str()
                .unwrap(),
        )
        .unwrap();

        let single_chunk = server
            .store()
            .get(&tenant("prepared_single"), &single_id)
            .await
            .unwrap()
            .unwrap();
        let batch_chunk = server
            .store()
            .get(&tenant("prepared_batch"), &batch_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch_chunk.tags, single_chunk.tags);
        assert!(single_chunk.tags.iter().any(|tag| tag == "priority:7"));

        // CLI add vs memory.add call share tags, tier, and retention windows.
        let progress_text = "Validation: scoped cache-key behavior passed the regression suite.";
        memd::cli::run_cli(
            server.store(),
            None,
            memd::cli::CliCommand::Add {
                tenant_id: Some("prepared_cli".to_string()),
                text: progress_text.to_string(),
                chunk_type: ChunkType::Summary,
                project_id: Some("p".to_string()),
                tags: Some(vec!["kind:progress".to_string()]),
                source_uri: None,
                source_path: None,
                warm: memd::cli::WarmMode::Off,
            },
        )
        .await
        .unwrap();
        let call_id = ChunkId::parse(
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add",
                    json!({
                        "tenant_id": "prepared_call",
                        "project_id": "p",
                        "text": progress_text,
                        "type": "summary",
                        "tags": ["kind:progress"]
                    }),
                )
                .await,
            )["chunk_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let cli_tenant = tenant("prepared_cli");
        let cli_chunk = server
            .store()
            .list_chunks_for_project(&cli_tenant, Some("p"), 10, 0)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let call_chunk = server
            .store()
            .get(&tenant("prepared_call"), &call_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cli_chunk.tags, call_chunk.tags);
        let cli_lifecycle = server
            .store()
            .get_with_lifecycle(&cli_tenant, &cli_chunk.chunk_id)
            .await
            .unwrap()
            .unwrap()
            .lifecycle;
        let call_lifecycle = server
            .store()
            .get_with_lifecycle(&tenant("prepared_call"), &call_id)
            .await
            .unwrap()
            .unwrap()
            .lifecycle;
        assert_eq!(cli_lifecycle.tier, call_lifecycle.tier);
        const WINDOW_TOLERANCE_MS: i64 = 5_000;
        let cli_expiry_delta = cli_lifecycle.expires_at_ms.unwrap() - cli_chunk.timestamp_created;
        let call_expiry_delta =
            call_lifecycle.expires_at_ms.unwrap() - call_chunk.timestamp_created;
        assert!(
            (cli_expiry_delta - call_expiry_delta).abs() <= WINDOW_TOLERANCE_MS,
            "expiry windows differ: cli={cli_expiry_delta}ms call={call_expiry_delta}ms"
        );
        let cli_review_delta = cli_lifecycle.review_after_ms.unwrap() - cli_chunk.timestamp_created;
        let call_review_delta =
            call_lifecycle.review_after_ms.unwrap() - call_chunk.timestamp_created;
        assert!(
            (cli_review_delta - call_review_delta).abs() <= WINDOW_TOLERANCE_MS,
            "review windows differ: cli={cli_review_delta}ms call={call_review_delta}ms"
        );
    }

    #[tokio::test]
    async fn supersede_admission_gate_and_episode_summary_guidance() {
        let (server, _tmp) = test_server().await;

        // Low-signal supersede replacement cannot bypass admission.
        let added = call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "prepared_supersede",
                "project_id": "p",
                "text": "Validation: old cache-key decision was recorded.",
                "type": "decision"
            }),
        )
        .await;
        let old_id = parse_result_text(&added)["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();
        let replacement = call_tool(
            &server,
            "memory.supersede",
            json!({
                "tenant_id": "prepared_supersede",
                "old_chunk_id": old_id,
                "project_id": "p",
                "new_text": "starting to inspect the code",
                "type": "summary",
                "tags": ["kind:progress"]
            }),
        )
        .await;
        assert!(
            replacement.get("error").is_some(),
            "low-signal replacement bypassed admission: {replacement}"
        );

        // Episode consolidation synthesis includes prepared Agent action guidance.
        for text in ["cache key failure reproduced", "tenant-scoped key fixed it"] {
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add",
                    json!({
                        "tenant_id": "prepared_episode",
                        "project_id": "p",
                        "episode_id": "e1",
                        "text": text,
                        "type": "doc"
                    }),
                )
                .await,
            );
        }
        let consolidated = call_tool(
            &server,
            "memory.consolidate_episode",
            json!({
                "tenant_id": "prepared_episode",
                "episode_id": "e1",
                "retain_source_chunks": false
            }),
        )
        .await;
        let summary_id = ChunkId::parse(
            parse_result_text(&consolidated)["summary_chunk_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let summary = server
            .store()
            .get(&tenant("prepared_episode"), &summary_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            summary.text.contains("Agent action:"),
            "episode synthesis lacks actionable guidance: {}",
            summary.text
        );
    }
}

mod segment_finalize_and_merge {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use memd::store::hybrid::HybridConfig;
    use memd::store::metadata::MetadataStore;
    use memd::store::persistent::{PersistentStore, PersistentStoreConfig};
    use memd::store::Store;
    use memd::types::{ChunkType, MemoryChunk, TenantId};
    use tempfile::tempdir;

    fn growth_config(path: &Path) -> PersistentStoreConfig {
        PersistentStoreConfig {
            data_dir: path.to_path_buf(),
            enable_dense_search: false,
            enable_hybrid_search: true,
            hybrid_config: Some(HybridConfig {
                dense_k: 0,
                enable_rerank: false,
                ..Default::default()
            }),
            backfill_hnsw_on_startup: false,
            ..Default::default()
        }
    }

    fn segment_dirs(root: &Path, tenant: &TenantId) -> Vec<PathBuf> {
        std::fs::read_dir(root.join("tenants").join(tenant.as_str()).join("segments"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect()
    }

    fn count_finalized_segments(root: &Path, tenant: &str) -> usize {
        let seg_dir = root.join("tenants").join(tenant).join("segments");
        if !seg_dir.exists() {
            return 0;
        }
        std::fs::read_dir(&seg_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().join("meta").exists())
            .count()
    }

    #[tokio::test]
    async fn merge_retains_sources_until_metadata_checkpoint_finishes() {
        let tmp = tempdir().unwrap();
        let tenant = TenantId::new("merge_busy").unwrap();
        let store = PersistentStore::open(growth_config(tmp.path())).unwrap();
        let live = store
            .add(MemoryChunk::new(
                tenant.clone(),
                "live payload",
                ChunkType::Doc,
            ))
            .await
            .unwrap();
        let deleted = store
            .add(MemoryChunk::new(
                tenant.clone(),
                "deleted payload",
                ChunkType::Doc,
            ))
            .await
            .unwrap();
        store.checkpoint_tenant_wal(&tenant).unwrap();
        store.delete(&tenant, &deleted).await.unwrap();
        store.checkpoint_tenant_wal(&tenant).unwrap();
        let sources = segment_dirs(tmp.path(), &tenant);
        let reader = rusqlite::Connection::open(tmp.path().join("metadata.db")).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        reader
            .query_row("SELECT COUNT(*) FROM chunks", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert!(
            store.rewrite_segments_for_tenant(&tenant).is_err(),
            "blocked metadata checkpoint must prevent source removal"
        );
        assert!(sources.iter().all(|path| path.exists()));
        assert_eq!(
            store.get(&tenant, &live).await.unwrap().unwrap().text,
            "live payload"
        );
        reader.execute_batch("COMMIT").unwrap();
        store.shutdown().unwrap();
        drop(store);
        let store = PersistentStore::open(growth_config(tmp.path())).unwrap();
        assert!(sources.iter().all(|path| !path.exists()));
        assert_eq!(segment_dirs(tmp.path(), &tenant).len(), 1);
        assert!(store.get(&tenant, &deleted).await.unwrap().is_none());
        assert!(store.get(&tenant, &live).await.unwrap().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn short_writer_lifetimes_bound_segments_and_amortize_copies() {
        use std::collections::{BTreeMap, HashSet};
        use std::os::unix::fs::MetadataExt;

        let tmp = tempdir().unwrap();
        let tenant = TenantId::new("growth").unwrap();
        let mut ids = Vec::new();
        let mut locations = BTreeMap::new();
        let mut moves = BTreeMap::new();
        for i in 0..300 {
            let before: Vec<_> = if i == 0 {
                Vec::new()
            } else {
                segment_dirs(tmp.path(), &tenant)
                    .into_iter()
                    .map(|dir| {
                        let file = dir.join("payload.bin");
                        let meta = file.metadata().unwrap();
                        (
                            file.clone(),
                            meta.ino(),
                            meta.modified().unwrap(),
                            std::fs::read(file).unwrap(),
                        )
                    })
                    .collect()
            };
            let store = PersistentStore::open(growth_config(tmp.path())).unwrap();
            for (file, ino, modified, bytes) in before {
                if file.exists() {
                    let meta = file.metadata().unwrap();
                    assert_eq!(meta.ino(), ino);
                    assert_eq!(meta.modified().unwrap(), modified);
                    assert_eq!(std::fs::read(file).unwrap(), bytes);
                }
            }
            for id in &ids {
                let row = store.metadata().get(&tenant, id).unwrap().unwrap();
                if locations
                    .insert(id.clone(), row.segment_id)
                    .is_some_and(|old| old != row.segment_id)
                {
                    *moves.entry(id.clone()).or_insert(0usize) += 1;
                }
            }
            let id = store
                .add(MemoryChunk::new(
                    tenant.clone(),
                    format!("lifetime payload record{i}"),
                    ChunkType::Doc,
                ))
                .await
                .unwrap();
            locations.insert(
                id.clone(),
                store
                    .metadata()
                    .get(&tenant, &id)
                    .unwrap()
                    .unwrap()
                    .segment_id,
            );
            ids.push(id);
            store.shutdown().unwrap();
        }
        let dirs = segment_dirs(tmp.path(), &tenant);
        let store = PersistentStore::open(growth_config(tmp.path())).unwrap();
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(
                store.get(&tenant, id).await.unwrap().unwrap().text,
                format!("lifetime payload record{i}")
            );
        }
        let found: HashSet<_> = store
            .search(&tenant, "lifetime", 300)
            .await
            .unwrap()
            .into_iter()
            .map(|chunk| chunk.chunk_id)
            .collect();
        assert_eq!(found, ids.into_iter().collect());
        assert!(
            dirs.len() <= 10,
            "300 short writers left {} directories",
            dirs.len()
        );
        assert!(
            moves.values().all(|count| *count <= 9),
            "a copy must advance a size tier: {moves:?}"
        );
        store.shutdown().unwrap();
        drop(store);

        let snapshot = || {
            let mut files = BTreeMap::new();
            for dir in segment_dirs(tmp.path(), &tenant) {
                let path = dir.join("payload.bin");
                let meta = path.metadata().unwrap();
                files.insert(
                    path.clone(),
                    (
                        meta.ino(),
                        meta.modified().unwrap(),
                        std::fs::read(path).unwrap(),
                    ),
                );
            }
            files
        };
        let before = snapshot();
        for _ in 0..5 {
            let store = PersistentStore::open(growth_config(tmp.path())).unwrap();
            store.shutdown().unwrap();
        }
        assert_eq!(
            snapshot(),
            before,
            "opens without new writes must do no merge work"
        );
    }

    #[tokio::test]
    async fn writer_reclaims_purged_payload_and_interrupted_merge_orphan() {
        let tmp = tempdir().unwrap();
        let tenant = TenantId::new("reclaim").unwrap();
        let secret = "PURGED_PLAINTEXT_MARKER_2B";
        let store = PersistentStore::open(growth_config(tmp.path())).unwrap();
        let live = store
            .add(MemoryChunk::new(
                tenant.clone(),
                "keep lifetime payload",
                ChunkType::Doc,
            ))
            .await
            .unwrap();
        let purged = store
            .add(MemoryChunk::new(tenant.clone(), secret, ChunkType::Doc))
            .await
            .unwrap();
        store.checkpoint_tenant_wal(&tenant).unwrap();
        store.delete(&tenant, &purged).await.unwrap();
        store.checkpoint_tenant_wal(&tenant).unwrap();
        store
            .metadata()
            .hard_delete_chunks(&tenant, std::slice::from_ref(&purged))
            .unwrap();
        store.shutdown().unwrap();
        drop(store);

        let original = segment_dirs(tmp.path(), &tenant).pop().unwrap();
        let orphan = original.parent().unwrap().join("seg_009000");
        std::fs::create_dir(&orphan).unwrap();
        for entry in std::fs::read_dir(&original).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), orphan.join(entry.file_name())).unwrap();
        }
        let store = PersistentStore::open(growth_config(tmp.path())).unwrap();
        assert!(store.get(&tenant, &purged).await.unwrap().is_none());
        assert_eq!(
            store.get(&tenant, &live).await.unwrap().unwrap().text,
            "keep lifetime payload"
        );
        store.shutdown().unwrap();
        assert!(!orphan.exists());
        for dir in segment_dirs(tmp.path(), &tenant) {
            let bytes = std::fs::read(dir.join("payload.bin")).unwrap();
            assert!(!bytes
                .windows(secret.len())
                .any(|window| window == secret.as_bytes()));
        }
    }

    #[tokio::test]
    async fn packing_deleted_only_segments_preserves_deletion_metadata() {
        let tmp = tempdir().unwrap();
        let tenant = TenantId::new("deleted_coordinates").unwrap();
        let config = || PersistentStoreConfig {
            enable_hybrid_search: false,
            ..growth_config(tmp.path())
        };
        let deleted;
        {
            let store = PersistentStore::open(config()).unwrap();
            deleted = store
                .add(MemoryChunk::new(tenant.clone(), "deleted", ChunkType::Doc))
                .await
                .unwrap();
            store.delete(&tenant, &deleted).await.unwrap();
            store.shutdown().unwrap();
        }
        for _ in 0..2 {
            let store = PersistentStore::open(config()).unwrap();
            store
                .add(MemoryChunk::new(tenant.clone(), "new live", ChunkType::Doc))
                .await
                .unwrap();
            assert_eq!(
                store.metadata().get_deleted_chunk_ids(&tenant).unwrap(),
                vec![deleted.clone()]
            );
            assert!(store.get(&tenant, &deleted).await.unwrap().is_none());
            store.shutdown().unwrap();
        }
    }

    #[tokio::test]
    async fn shutdown_finalizes_tiny_segment_and_is_idempotent() {
        let tmp = tempdir().unwrap();
        let config = PersistentStoreConfig {
            data_dir: tmp.path().to_path_buf(),
            enable_dense_search: false,
            enable_hybrid_search: false,
            backfill_hnsw_on_startup: false,
            segment_max_chunks: 10_000,
            ..Default::default()
        };
        let store = Arc::new(PersistentStore::open(config).expect("persistent store"));
        let tenant = TenantId::new("t1").unwrap();

        for i in 0..3 {
            store
                .add(MemoryChunk::new(
                    tenant.clone(),
                    format!("chunk {i}"),
                    ChunkType::Doc,
                ))
                .await
                .unwrap();
        }

        store.shutdown().unwrap();
        assert_eq!(count_finalized_segments(tmp.path(), "t1"), 1);

        // Repeated shutdown must not create extra segments.
        store.shutdown().unwrap();
        assert_eq!(count_finalized_segments(tmp.path(), "t1"), 1);
    }

    #[tokio::test]
    async fn unfinalized_chunks_survive_restart_via_wal_recovery() {
        let tmp = tempdir().unwrap();
        let make_config = || PersistentStoreConfig {
            data_dir: tmp.path().to_path_buf(),
            enable_dense_search: false,
            enable_hybrid_search: false,
            backfill_hnsw_on_startup: false,
            segment_max_chunks: 10_000,
            ..Default::default()
        };
        let tenant = TenantId::new("t3").unwrap();

        let id = {
            let store = Arc::new(PersistentStore::open(make_config()).expect("persistent store"));
            let id = store
                .add(MemoryChunk::new(
                    tenant.clone(),
                    "must-survive-restart",
                    ChunkType::Doc,
                ))
                .await
                .unwrap();
            store.shutdown().unwrap();
            id
        };
        let old_segment = tmp.path().join("tenants/t3/segments/seg_000001");
        std::fs::remove_file(old_segment.join("meta")).unwrap();

        let store2 = Arc::new(PersistentStore::open(make_config()).expect("persistent store"));
        let recovered = store2.get(&tenant, &id).await.unwrap();
        assert_eq!(recovered.unwrap().text, "must-survive-restart");
        assert!(!old_segment.exists());
    }

    #[tokio::test]
    async fn wal_checkpoint_finalizes_active_segment_immediately_and_survives_shutdown() {
        let tmp = tempdir().unwrap();
        let config = PersistentStoreConfig {
            data_dir: tmp.path().to_path_buf(),
            enable_dense_search: false,
            enable_hybrid_search: false,
            backfill_hnsw_on_startup: false,
            segment_max_chunks: 10_000,
            wal_checkpoint_interval: 1,
            ..Default::default()
        };
        let store = Arc::new(PersistentStore::open(config).expect("persistent store"));
        let tenant = TenantId::new("t5").unwrap();

        // First add triggers WAL checkpoint, which must finalize immediately before shutdown.
        store
            .add(MemoryChunk::new(
                tenant.clone(),
                "checkpointed",
                ChunkType::Doc,
            ))
            .await
            .unwrap();
        assert!(
            count_finalized_segments(tmp.path(), "t5") >= 1,
            "a written checkpoint requires an already-finalized segment"
        );

        for i in 1..=2 {
            store
                .add(MemoryChunk::new(
                    tenant.clone(),
                    format!("chunk {i}"),
                    ChunkType::Doc,
                ))
                .await
                .unwrap();
        }
        store.shutdown().unwrap();
        assert!(count_finalized_segments(tmp.path(), "t5") >= 1);
    }
}

mod hnsw_persistence {
    use std::fs;
    use std::io::Write;

    use memd::index::{HnswConfig, HnswIndex};
    use memd::types::ChunkId;
    use memd::MemdError;
    use tempfile::TempDir;

    fn normalize(v: &mut [f32]) {
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in v.iter_mut() {
                *x /= norm;
            }
        }
    }

    fn unit_vec(mut v: Vec<f32>) -> Vec<f32> {
        normalize(&mut v);
        v
    }

    #[test]
    fn hnsw_round_trip_batch_large_index_and_legacy_config_serde() {
        // 1. Legacy config without persist_graph_dump defaults it to true.
        let legacy_json = r#"{
            "max_connections": 16,
            "ef_construction": 200,
            "ef_search": 50,
            "max_elements": 100,
            "dimension": 4
        }"#;
        let legacy_cfg: HnswConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(legacy_cfg.persist_graph_dump);

        // 2. Round-trip with score parity.
        let temp_dir = TempDir::new().unwrap();
        let index_path = temp_dir.path().join("test_index");
        let config = HnswConfig {
            max_connections: 16,
            ef_construction: 100,
            ef_search: 50,
            max_elements: 1000,
            dimension: 4,
            persist_graph_dump: true,
            search_lock_budget_ms: None,
            backfill_hnsw_on_startup: false,
        };
        let index = HnswIndex::with_persistence(config.clone(), &index_path).unwrap();
        let (c1, c2, c3) = (ChunkId::new(), ChunkId::new(), ChunkId::new());
        index
            .insert(&c1, &unit_vec(vec![1.0, 0.0, 0.0, 0.0]))
            .unwrap();
        index
            .insert(&c2, &unit_vec(vec![0.0, 1.0, 0.0, 0.0]))
            .unwrap();
        index
            .insert(&c3, &unit_vec(vec![0.9, 0.1, 0.0, 0.0]))
            .unwrap();
        index.save().unwrap();
        let query = unit_vec(vec![1.0, 0.0, 0.0, 0.0]);
        let before = index.search(&query, 2).unwrap();
        assert_eq!(before.len(), 2);
        assert_eq!(before[0].chunk_id, c1);
        drop(index);

        let loaded = HnswIndex::load(&index_path, config).unwrap();
        assert_eq!(loaded.rebuild_stats(), (3, 3));
        let after = loaded.search(&query, 2).unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(before[0].chunk_id, after[0].chunk_id);
        assert!((before[0].score - after[0].score).abs() < 0.001);

        // 3. Batch insert persistence.
        let batch_path = temp_dir.path().join("test_batch");
        let batch_cfg = HnswConfig {
            dimension: 4,
            ..Default::default()
        };
        let batch_idx = HnswIndex::with_persistence(batch_cfg.clone(), &batch_path).unwrap();
        let items: Vec<_> = (0..10)
            .map(|i| {
                (
                    ChunkId::new(),
                    unit_vec(vec![
                        i as f32,
                        (i + 1) as f32,
                        (i + 2) as f32,
                        (i + 3) as f32,
                    ]),
                )
            })
            .collect();
        batch_idx.insert_batch(&items).unwrap();
        batch_idx.save().unwrap();
        drop(batch_idx);
        assert_eq!(
            HnswIndex::load(&batch_path, batch_cfg)
                .unwrap()
                .rebuild_stats(),
            (10, 10)
        );

        // 4. Large 384-d index persistence.
        let large_path = temp_dir.path().join("test_large");
        let large_cfg = HnswConfig {
            dimension: 384,
            max_elements: 10_000,
            ..Default::default()
        };
        let large_idx = HnswIndex::with_persistence(large_cfg.clone(), &large_path).unwrap();
        for i in 0..100 {
            let emb = unit_vec((0..384).map(|j| (i * 384 + j) as f32).collect());
            large_idx.insert(&ChunkId::new(), &emb).unwrap();
        }
        large_idx.save().unwrap();
        drop(large_idx);
        let large_loaded = HnswIndex::load(&large_path, large_cfg).unwrap();
        assert_eq!(large_loaded.rebuild_stats(), (100, 100));
        let mut q384 = vec![0.0; 384];
        q384[0] = 1.0;
        assert!(!large_loaded.search(&q384, 5).unwrap().is_empty());
    }

    #[test]
    fn hnsw_missing_corrupted_and_dimension_mismatch_recovery() {
        let temp_dir = TempDir::new().unwrap();
        let cfg4 = HnswConfig {
            dimension: 4,
            ..Default::default()
        };

        // 1. Missing cache with empty legacy mapping.json loads empty.
        let missing_path = temp_dir.path().join("test_missing");
        fs::create_dir_all(&missing_path).unwrap();
        let mapping = serde_json::json!({
            "id_to_chunk": {},
            "chunk_to_id": {},
            "next_id": 0,
            "version": 0
        });
        fs::write(
            missing_path.join("mapping.json"),
            serde_json::to_vec(&mapping).unwrap(),
        )
        .unwrap();
        let loaded_missing = HnswIndex::load(&missing_path, cfg4.clone()).unwrap();
        assert!(loaded_missing.cache_is_empty());
        assert_eq!(loaded_missing.len(), 0);

        // 2. Corrupted embeddings.bin is deleted and recovers to empty cache.
        let corrupt_path = temp_dir.path().join("test_corrupt");
        {
            let idx = HnswIndex::with_persistence(cfg4.clone(), &corrupt_path).unwrap();
            idx.insert(&ChunkId::new(), &unit_vec(vec![1.0, 0.0, 0.0, 0.0]))
                .unwrap();
            idx.save().unwrap();
        }
        let cache_path = corrupt_path.join("embeddings.bin");
        let mut data = fs::read(&cache_path).unwrap();
        data[10] ^= 0xFF;
        fs::write(&cache_path, data).unwrap();
        let loaded_corrupt = HnswIndex::load(&corrupt_path, cfg4.clone()).unwrap();
        assert!(loaded_corrupt.cache_is_empty());
        assert!(!cache_path.exists());

        // 3. Dimension mismatch refuses loudly keeping cache; backfill_hnsw_on_startup migrates.
        let mismatch_path = temp_dir.path().join("test_dim_mismatch");
        {
            let idx = HnswIndex::with_persistence(cfg4, &mismatch_path).unwrap();
            idx.insert(&ChunkId::new(), &unit_vec(vec![1.0, 0.0, 0.0, 0.0]))
                .unwrap();
            idx.save().unwrap();
        }
        match HnswIndex::load(
            &mismatch_path,
            HnswConfig {
                dimension: 8,
                ..Default::default()
            },
        ) {
            Err(MemdError::DenseIndexModelMismatch {
                store_dim: 4,
                model_dim: 8,
                ..
            }) => {}
            Err(other) => panic!("expected DenseIndexModelMismatch, got {other:?}"),
            Ok(_) => panic!("dimension mismatch must error"),
        }
        assert!(mismatch_path.join("embeddings.bin").exists());

        let migrated = HnswIndex::load(
            &mismatch_path,
            HnswConfig {
                dimension: 8,
                backfill_hnsw_on_startup: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(migrated.cache_is_empty());
    }

    #[test]
    fn hnsw_save_after_reload_no_orphans_and_partial_dump_fallback() {
        let dir = TempDir::new().unwrap();
        let config = HnswConfig {
            max_elements: 100,
            dimension: 4,
            ..Default::default()
        };

        // 1. Reload + insert + save must not create graph-*.hnsw.* orphans.
        let orphan_path = dir.path().join("no_orphans");
        {
            let index = HnswIndex::with_persistence(config.clone(), &orphan_path).unwrap();
            index
                .insert(&ChunkId::new(), &unit_vec(vec![1.0, 0.0, 0.0, 0.0]))
                .unwrap();
            index.save().unwrap();
        }
        {
            let index = HnswIndex::with_persistence(config.clone(), &orphan_path).unwrap();
            index
                .insert(&ChunkId::new(), &unit_vec(vec![0.0, 1.0, 0.0, 0.0]))
                .unwrap();
            index.save().unwrap();
        }
        let orphans = fs::read_dir(&orphan_path)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.starts_with("graph-")
                    && (name.ends_with(".hnsw.graph") || name.ends_with(".hnsw.data"))
            })
            .count();
        assert_eq!(orphans, 0);

        // 2. Partial/corrupted canonical dump falls back cleanly to cache rebuild.
        let partial_path = dir.path().join("partial_dump");
        let chunk_id = ChunkId::new();
        {
            let index = HnswIndex::with_persistence(config.clone(), &partial_path).unwrap();
            index
                .insert(&chunk_id, &unit_vec(vec![1.0, 0.0, 0.0, 0.0]))
                .unwrap();
            index.save().unwrap();
        }
        for f in ["graph.hnsw.graph", "graph.hnsw.data"] {
            let mut h = fs::File::create(partial_path.join(f)).unwrap();
            h.write_all(&[0u8; 64]).unwrap();
        }
        let reloaded = HnswIndex::with_persistence(config, &partial_path).unwrap();
        let results = reloaded
            .search(&unit_vec(vec![1.0, 0.0, 0.0, 0.0]), 1)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chunk_id, chunk_id);
    }

    #[test]
    fn hnsw_persist_graph_dump_disabled_uses_cache_only() {
        let dir = TempDir::new().unwrap();
        let disabled_cfg = HnswConfig {
            max_elements: 100,
            dimension: 4,
            persist_graph_dump: false,
            search_lock_budget_ms: None,
            ..Default::default()
        };

        // 1. Fresh save writes only cache + mapping.bin, never graph.hnsw.*.
        let cache_only_path = dir.path().join("cache_only");
        let chunk_id = ChunkId::new();
        {
            let index =
                HnswIndex::with_persistence(disabled_cfg.clone(), &cache_only_path).unwrap();
            index
                .insert(&chunk_id, &unit_vec(vec![1.0, 0.0, 0.0, 0.0]))
                .unwrap();
            index.save().unwrap();
        }
        assert!(cache_only_path.join("embeddings.bin").exists());
        assert!(cache_only_path.join("mapping.bin").exists());
        assert!(!cache_only_path.join("graph.hnsw.graph").exists());
        assert!(!cache_only_path.join("graph.hnsw.data").exists());

        let reloaded = HnswIndex::with_persistence(disabled_cfg.clone(), &cache_only_path).unwrap();
        let results = reloaded
            .search(&unit_vec(vec![1.0, 0.0, 0.0, 0.0]), 1)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chunk_id, chunk_id);
        assert!(results[0].score > 0.99);

        // 2. Ignores corrupted stale graph.hnsw.data left from an earlier dump-enabled run.
        let toggle_path = dir.path().join("toggle_dump");
        let dumped_cfg = HnswConfig {
            max_elements: 100,
            dimension: 4,
            persist_graph_dump: true,
            search_lock_budget_ms: None,
            ..Default::default()
        };
        let live_id = ChunkId::new();
        {
            let index = HnswIndex::with_persistence(dumped_cfg, &toggle_path).unwrap();
            index
                .insert(&live_id, &unit_vec(vec![1.0, 0.0, 0.0, 0.0]))
                .unwrap();
            index.save().unwrap();
        }
        assert!(toggle_path.join("graph.hnsw.graph").exists());
        {
            let mut h = fs::OpenOptions::new()
                .write(true)
                .truncate(false)
                .open(toggle_path.join("graph.hnsw.data"))
                .unwrap();
            h.set_len(8).unwrap();
            h.write_all(&[0u8; 8]).unwrap();
        }
        let reloaded = HnswIndex::with_persistence(disabled_cfg, &toggle_path).unwrap();
        let results = reloaded
            .search(&unit_vec(vec![1.0, 0.0, 0.0, 0.0]), 1)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chunk_id, live_id);
    }

    #[test]
    fn hnsw_bincode_mapping_and_legacy_json_migration() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("warm_index");
        let config = HnswConfig {
            dimension: 4,
            max_elements: 100,
            ..Default::default()
        };

        // Fresh save writes mapping.bin, not mapping.json.
        let chunk_id = ChunkId::new();
        {
            let index = HnswIndex::with_persistence(config.clone(), &path).unwrap();
            index
                .insert(&chunk_id, &unit_vec(vec![1.0, 0.0, 0.0, 0.0]))
                .unwrap();
            index.save().unwrap();
        }
        assert!(path.join("mapping.bin").exists());
        assert!(!path.join("mapping.json").exists());

        // Convert mapping.bin -> legacy mapping.json.
        let bin_bytes = fs::read(path.join("mapping.bin")).unwrap();
        let (legacy_mapping, _len): (memd::index::hnsw::IndexMapping, _) =
            bincode::serde::decode_from_slice(&bin_bytes, bincode::config::standard()).unwrap();
        fs::remove_file(path.join("mapping.bin")).unwrap();
        fs::write(
            path.join("mapping.json"),
            serde_json::to_vec(&legacy_mapping).unwrap(),
        )
        .unwrap();

        // Reload falls back to legacy mapping.json and preserves search; next save replaces it.
        let reloaded = HnswIndex::with_persistence(config, &path).unwrap();
        assert_eq!(reloaded.len(), 1);
        let results = reloaded
            .search(&unit_vec(vec![1.0, 0.0, 0.0, 0.0]), 1)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].chunk_id, chunk_id);

        reloaded.save().unwrap();
        assert!(path.join("mapping.bin").exists());
        assert!(!path.join("mapping.json").exists());
    }
}

#[cfg(unix)]
mod usage_ledger {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::sync::Once;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use rusqlite::Connection;
    use serde_json::Value;
    use tempfile::tempdir;

    fn memd_bin() -> &'static str {
        static UNCAP: Once = Once::new();
        UNCAP.call_once(|| std::env::set_var("MEMD_WARM_MAX_WORKERS", "1000000"));
        env!("CARGO_BIN_EXE_memd")
    }

    #[derive(Debug)]
    struct UsageRow {
        op: String,
        outcome: String,
        tenant: Option<String>,
        project: Option<String>,
        chunk_count: Option<i64>,
        bytes: Option<i64>,
        detail: Option<String>,
    }

    #[derive(Debug)]
    struct WorkerGuard {
        data_dir: PathBuf,
    }

    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            let _ = Command::new(memd_bin())
                .arg("--data-dir")
                .arg(&self.data_dir)
                .args(["warm", "stop"])
                .output();
            for pid in warm_pids(&self.data_dir) {
                if pid_is_running(pid) {
                    let _ = Command::new("kill").arg(pid.to_string()).status();
                }
            }
        }
    }

    fn nonce() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos()
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_millis() as i64
    }

    fn warm_pids(data_dir: &Path) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir(data_dir.join("warm")) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path().join("memd.pid"))
            .filter(|path| path.is_file())
            .filter_map(|path| {
                std::fs::read_to_string(path)
                    .ok()
                    .and_then(|text| text.lines().next()?.trim().parse::<u32>().ok())
            })
            .collect()
    }

    fn pid_is_running(pid: u32) -> bool {
        Path::new("/proc").join(pid.to_string()).exists()
    }

    fn start_worker(data_dir: &Path) -> (WorkerGuard, u32) {
        let output = Command::new(memd_bin())
            .arg("--data-dir")
            .arg(data_dir)
            .args(["warm", "start"])
            .output()
            .expect("run memd warm start");
        assert!(
            output.status.success(),
            "warm start failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        let value: Value = serde_json::from_slice(&output.stdout).expect("warm start JSON");
        let pid = value
            .get("pid")
            .and_then(Value::as_u64)
            .or_else(|| value.pointer("/result/pid").and_then(Value::as_u64))
            .and_then(|pid| u32::try_from(pid).ok())
            .or_else(|| warm_pids(data_dir).into_iter().next())
            .expect("worker pid");
        assert!(pid_is_running(pid), "worker pid {pid} is not running");
        (
            WorkerGuard {
                data_dir: data_dir.to_path_buf(),
            },
            pid,
        )
    }

    fn stop_worker(data_dir: &Path) {
        let output = Command::new(memd_bin())
            .arg("--data-dir")
            .arg(data_dir)
            .args(["warm", "stop"])
            .output()
            .expect("run memd warm stop");
        assert!(
            output.status.success(),
            "warm stop failed: stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn usage_rows(data_dir: &Path) -> Vec<UsageRow> {
        let conn = Connection::open(data_dir.join("metadata.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT op, outcome, tenant, project, chunk_count, bytes, detail
                 FROM usage_events
                 ORDER BY id",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok(UsageRow {
                op: row.get(0)?,
                outcome: row.get(1)?,
                tenant: row.get(2)?,
                project: row.get(3)?,
                chunk_count: row.get(4)?,
                bytes: row.get(5)?,
                detail: row.get(6)?,
            })
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
    }

    fn count_op(rows: &[UsageRow], op: &str) -> usize {
        rows.iter().filter(|row| row.op == op).count()
    }

    fn add_command(data_dir: &Path, warm: &str, text: &str, tags: &str) -> Command {
        let mut command = Command::new(memd_bin());
        command
            .arg("--data-dir")
            .arg(data_dir)
            .args([
                "add",
                "--warm",
                warm,
                "--tenant-id",
                "t",
                "--project-id",
                "p",
                "--chunk-type",
                "summary",
                "--tags",
                tags,
                "--text",
            ])
            .arg(text)
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "10000");
        command
    }

    fn assert_add_success(mut command: Command) -> Output {
        let output = command.output().expect("run memd add");
        assert!(
            output.status.success(),
            "add failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        output
    }

    fn search_command(data_dir: &Path, warm: &str, query: &str) -> Command {
        let mut command = Command::new(memd_bin());
        command
            .arg("--data-dir")
            .arg(data_dir)
            .args([
                "search",
                "--warm",
                warm,
                "--tenant-id",
                "t",
                "--project-id",
                "p",
                "--query",
            ])
            .arg(query);
        command
    }

    fn admitted_text(token: &str) -> String {
        format!("Validation: cargo test -p memd passed after fixing usage ledger token {token}.")
    }

    #[test]
    fn direct_add_delete_readonly_and_escape_hatch_recording() {
        let tmp = tempdir().unwrap();

        // 1. Admitted direct add records fields; read-only search records nothing.
        let dir_ok = tmp.path().join("ok");
        let tok_ok = format!("usage_direct_add_{}", nonce());
        let text_ok = admitted_text(&tok_ok);
        let add = assert_add_success(add_command(&dir_ok, "off", &text_ok, "kind:progress"));
        let rows = usage_rows(&dir_ok);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].op, "add");
        assert_eq!(rows[0].outcome, "admitted");
        assert_eq!(rows[0].tenant.as_deref(), Some("t"));
        assert_eq!(rows[0].project.as_deref(), Some("p"));
        assert_eq!(rows[0].chunk_count, Some(1));
        assert_eq!(rows[0].bytes, Some(text_ok.len() as i64));

        let search = search_command(&dir_ok, "off", &tok_ok).output().unwrap();
        assert!(search.status.success());
        let after_search = usage_rows(&dir_ok);
        assert_eq!(after_search.len(), 1);
        assert_eq!(count_op(&after_search, "search"), 0);

        // 2. Delete existing chunk -> ok, second delete -> not_found.
        let chunk_id = serde_json::from_slice::<Value>(&add.stdout).unwrap()["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();
        let delete_json = format!(r#"{{"tenant_id":"t","chunk_id":"{chunk_id}"}}"#);
        for _ in 0..2 {
            let del = Command::new(memd_bin())
                .arg("--data-dir")
                .arg(&dir_ok)
                .args(["call", "memory.delete", "--warm", "off", "--json"])
                .arg(&delete_json)
                .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "10000")
                .output()
                .unwrap();
            assert!(del.status.success());
        }
        let rows = usage_rows(&dir_ok);
        let deletes: Vec<_> = rows.iter().filter(|r| r.op == "delete").collect();
        assert_eq!(deletes.len(), 2, "{rows:?}");
        assert_eq!(deletes[0].outcome, "ok");
        assert_eq!(deletes[0].chunk_count, Some(1));
        assert_eq!(deletes[1].outcome, "not_found");
        assert_eq!(deletes[1].chunk_count, Some(0));

        // 3. Rejected direct add records reason and chunk_count=0.
        let dir_rej = tmp.path().join("rej");
        let rej_text = format!("starting to inspect the code {}", nonce());
        let rej = add_command(&dir_rej, "off", &rej_text, "kind:progress")
            .output()
            .unwrap();
        assert!(!rej.status.success());
        let rej_rows = usage_rows(&dir_rej);
        assert_eq!(rej_rows.len(), 1);
        assert_eq!(rej_rows[0].op, "add");
        assert!(rej_rows[0].outcome.starts_with("rejected:"), "{rej_rows:?}");
        assert_eq!(rej_rows[0].chunk_count, Some(0));

        // 4. MEMD_USAGE_LEDGER=off escape hatch suppresses recording.
        let dir_off = tmp.path().join("off");
        let mut cmd = add_command(
            &dir_off,
            "off",
            &admitted_text(&format!("escape_{}", nonce())),
            "kind:progress",
        );
        cmd.env("MEMD_USAGE_LEDGER", "off");
        assert_add_success(cmd);
        assert!(usage_rows(&dir_off).is_empty());
    }

    #[test]
    fn worker_search_and_agent_context_record_events() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, _pid) = start_worker(&data_dir);
        let token = format!("usage_worker_search_{}", nonce());
        let text = admitted_text(&token);

        let miss = format!("usage_zero_hit_{}", nonce());
        assert!(search_command(&data_dir, "required", &miss)
            .output()
            .unwrap()
            .status
            .success());
        let rows = usage_rows(&data_dir);
        assert!(rows
            .iter()
            .any(|row| row.op == "search" && row.outcome == "zero_hits"));

        assert_add_success(add_command(&data_dir, "required", &text, "kind:progress"));
        assert!(search_command(&data_dir, "required", &token)
            .output()
            .unwrap()
            .status
            .success());

        let rows = usage_rows(&data_dir);
        let hit_row = rows
            .iter()
            .find(|row| row.op == "search" && row.outcome.starts_with("hits:"))
            .expect("search hit usage row");
        let hits: i64 = hit_row
            .outcome
            .strip_prefix("hits:")
            .unwrap()
            .parse()
            .unwrap();
        assert!(hits >= 1);
        let detail = hit_row.detail.as_deref().expect("search detail");
        assert!(detail.contains("\"q_len\""), "{detail}");
        assert!(detail.contains("\"k\""), "{detail}");
        assert!(detail.contains("\"q_hash\""), "{detail}");
        assert!(!detail.contains(&token), "{detail}");

        let search_rows_before = count_op(&rows, "search");
        let agent_context = Command::new(memd_bin())
            .arg("--data-dir")
            .arg(&data_dir)
            .args([
                "agent-context",
                "--warm",
                "required",
                "--tenant-id",
                "t",
                "--query",
            ])
            .arg(&token)
            .args(["--k", "2"])
            .output()
            .unwrap();
        assert!(agent_context.status.success());

        let rows = usage_rows(&data_dir);
        assert_eq!(count_op(&rows, "search"), search_rows_before);
        let agent_rows: Vec<_> = rows
            .iter()
            .filter(|row| row.op == "agent_context")
            .collect();
        assert_eq!(agent_rows.len(), 1);
        assert!(agent_rows[0].chunk_count.unwrap_or(0) >= 1);

        stop_worker(&data_dir);
        drop(guard);
    }

    #[test]
    fn retention_sweep_on_writer_open() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let first = admitted_text(&format!("usage_retention_first_{}", nonce()));
        let second = admitted_text(&format!("usage_retention_second_{}", nonce()));

        assert_add_success(add_command(&data_dir, "off", &first, "kind:progress"));
        let conn = Connection::open(data_dir.join("metadata.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute(
            "INSERT INTO usage_events (
                ts_unix_ms, op, tenant, project, outcome, chunk_count, bytes, detail
             )
             VALUES (?1, 'synthetic_old', 't', 'p', 'old', 0, NULL, NULL)",
            rusqlite::params![now_ms().saturating_sub(200 * 86_400_000)],
        )
        .unwrap();
        drop(conn);

        assert_add_success(add_command(&data_dir, "off", &second, "kind:progress"));
        let rows = usage_rows(&data_dir);
        assert_eq!(count_op(&rows, "add"), 2);
        assert_eq!(count_op(&rows, "synthetic_old"), 0);
    }
}
