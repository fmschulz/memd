//! OMF 1.0 export/import, preview-vs-import parity, CLI, and MCP roundtrip
//! integration tests (Tracks F2–F6 and G3 markdown CLI export).

mod common;
use common::*;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use memd::error::MemdError;
use memd::omf::export::{export_omf, ExportOptions};
use memd::omf::import::{
    import_omf, preview_omf_import, ImportOptions, ImportResult, PreviewResult,
};
use memd::omf::{OmfDocument, OmfItem, OmfSource, MEMD_EXT_VERSION, OMF_VERSION};
use memd::store::metadata::{ChunkMetadata, MetadataStore};
use memd::store::persistent::{PersistentStore, PersistentStoreConfig};
use memd::store::Store;
use memd::types::lifecycle::{LifecycleDelta, MemoryTier};
use memd::types::{ChunkId, ChunkStatus, ChunkType, MemoryChunk, ProjectId};
use serde_json::{json, Value};

fn make_item(content: &str, project: Option<&str>) -> OmfItem {
    OmfItem {
        content: content.into(),
        extensions: project
            .map(|p| json!({"memd": {"v": MEMD_EXT_VERSION, "project_id": p}}))
            .unwrap_or_else(|| json!({"memd": {"v": MEMD_EXT_VERSION}})),
        ..Default::default()
    }
}

fn make_doc(source_app: &str, memories: Vec<OmfItem>) -> OmfDocument {
    OmfDocument {
        omf: OMF_VERSION.into(),
        exported_at: "2026-04-18T00:00:00Z".into(),
        source: Some(OmfSource {
            app: source_app.into(),
        }),
        memories,
    }
}

fn trusted_doc_with(memories: Vec<OmfItem>) -> OmfDocument {
    OmfDocument {
        omf: OMF_VERSION.to_string(),
        exported_at: "2026-04-20T00:00:00Z".to_string(),
        source: Some(OmfSource {
            app: "memd".to_string(),
        }),
        memories,
    }
}

fn trusted_item_with(content: &str, memd_ext: Value) -> OmfItem {
    OmfItem {
        content: content.to_string(),
        extensions: json!({ "memd": memd_ext }),
        ..Default::default()
    }
}

fn walk_md_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn visit(dir: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    visit(&p, out);
                } else if p.extension().and_then(|s| s.to_str()) == Some("md") {
                    out.push(p);
                }
            }
        }
    }
    visit(root, &mut out);
    out
}

// -------------------------------------------------------------------------
// Pre-write validation, rollback, and edge-merge regressions.
// -------------------------------------------------------------------------

#[tokio::test]
async fn prevalidates_all_lifecycles_before_any_write() {
    let (server, _tmp) = test_server().await;
    let store = server.store().as_persistent().unwrap();
    let doc = trusted_doc_with(vec![
        trusted_item_with("valid first memory", json!({"v": 1})),
        trusted_item_with(
            "invalid second memory",
            json!({"v": 1, "lifecycle": {"tier": "invalid"}}),
        ),
    ]);
    assert!(
        import_omf(store, &tenant("atomic"), &doc, ImportOptions::default())
            .await
            .is_err()
    );
    assert_eq!(
        store.stats(&tenant("atomic")).await.unwrap().total_chunks,
        0
    );
}

#[tokio::test]
async fn storage_error_rolls_back_and_stays_rolled_back() {
    let tmp = tempfile::tempdir().unwrap();
    let config = PersistentStoreConfig {
        data_dir: tmp.path().into(),
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    };
    let store = PersistentStore::open(config.clone()).unwrap();
    let conn = rusqlite::Connection::open(tmp.path().join("metadata.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_import BEFORE INSERT ON chunks
        WHEN NEW.canonical_text = 'reject second memory'
        BEGIN SELECT RAISE(ABORT, 'injected import failure'); END;",
    )
    .unwrap();
    let doc = trusted_doc_with(vec![
        trusted_item_with("valid first memory", json!({"v": 1})),
        trusted_item_with("reject second memory", json!({"v": 1})),
    ]);
    let error = import_omf(&store, &tenant("atomic"), &doc, ImportOptions::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("injected import failure"));
    assert_eq!(
        store.stats(&tenant("atomic")).await.unwrap().total_chunks,
        0
    );
    conn.execute_batch("DROP TRIGGER reject_import").unwrap();
    drop(conn);
    drop(store);
    let reopened = PersistentStore::open(config).unwrap();
    assert_eq!(
        reopened
            .stats(&tenant("atomic"))
            .await
            .unwrap()
            .total_chunks,
        0
    );
}

#[tokio::test]
async fn edge_error_preserves_existing_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let config = PersistentStoreConfig {
        data_dir: tmp.path().into(),
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    };
    let store = PersistentStore::open(config.clone()).unwrap();
    let scope = tenant("edge_atomic");
    let existing = store
        .add(MemoryChunk::new(
            scope.clone(),
            "original memory",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    let conn = rusqlite::Connection::open(tmp.path().join("metadata.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_edge BEFORE UPDATE OF superseded_by ON chunks
        BEGIN SELECT RAISE(ABORT, 'injected edge failure'); END;",
    )
    .unwrap();
    let old = ChunkId::new();
    let new = ChunkId::new();
    let doc = trusted_doc_with(vec![
        trusted_item_with(
            "original memory",
            json!({"v": 1, "chunk_id": old.to_string(),
            "lifecycle": {"status": "superseded", "superseded_by": new.to_string()}}),
        ),
        trusted_item_with(
            "replacement memory",
            json!({"v": 1, "chunk_id": new.to_string(),
            "lifecycle": {"supersedes": old.to_string()}}),
        ),
    ]);
    let error = import_omf(&store, &scope, &doc, ImportOptions::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("injected edge failure"));
    let meta = store.metadata().get(&scope, &existing).unwrap().unwrap();
    assert_eq!(meta.status, ChunkStatus::Final);
    assert!(meta.lifecycle.superseded_by.is_none());
    assert_eq!(store.stats(&scope).await.unwrap().total_chunks, 1);
    conn.execute_batch("DROP TRIGGER reject_edge").unwrap();
    drop(conn);
    drop(store);
    let reopened = PersistentStore::open(config).unwrap();
    assert_eq!(reopened.stats(&scope).await.unwrap().total_chunks, 1);
    assert_eq!(
        reopened
            .metadata()
            .get(&scope, &existing)
            .unwrap()
            .unwrap()
            .status,
        ChunkStatus::Final
    );
}

#[tokio::test]
async fn maps_existing_duplicates_into_edges_and_rejects_predecessor_conflict() {
    let (server, _tmp) = test_server().await;
    let store = server.store().as_persistent().unwrap();

    // 1. Existing duplicate maps cleanly into supersession edge, and rerun is idempotent.
    let scope = tenant("merge");
    let existing = store
        .add(MemoryChunk::new(
            scope.clone(),
            "original memory",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    let old = ChunkId::new();
    let new = ChunkId::new();
    let doc = trusted_doc_with(vec![
        trusted_item_with(
            "original memory",
            json!({"v": 1, "chunk_id": old.to_string(),
            "lifecycle": {"status": "superseded", "superseded_by": new.to_string()}}),
        ),
        trusted_item_with(
            "replacement memory",
            json!({"v": 1, "chunk_id": new.to_string(),
            "lifecycle": {"supersedes": old.to_string()}}),
        ),
    ]);
    let result = import_omf(store, &scope, &doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!((result.imported, result.duplicates), (1, 1));
    let meta = store.metadata().get(&scope, &existing).unwrap().unwrap();
    assert_eq!(meta.status, ChunkStatus::Superseded);
    let successor = meta.lifecycle.superseded_by.unwrap();
    assert_eq!(
        store
            .metadata()
            .get(&scope, &successor)
            .unwrap()
            .unwrap()
            .lifecycle
            .supersedes,
        Some(existing)
    );
    let rerun = import_omf(store, &scope, &doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!((rerun.imported, rerun.duplicates), (0, 2));

    // 2. Conflicting predecessor on an already-linked row fails without mutating existing edge.
    let conflict_scope = tenant("edge_conflict");
    let orig = store
        .add(MemoryChunk::new(
            conflict_scope.clone(),
            "original version",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    let current = store
        .supersede_chunk_with_lifecycle(
            &conflict_scope,
            &orig,
            MemoryChunk::new(conflict_scope.clone(), "current version", ChunkType::Doc),
            LifecycleDelta::default(),
        )
        .await
        .unwrap();
    let imported_old = ChunkId::new();
    let imported_new = ChunkId::new();
    let conflict_doc = trusted_doc_with(vec![
        trusted_item_with(
            "a conflicting original",
            json!({"v": 1, "chunk_id": imported_old.to_string()}),
        ),
        trusted_item_with(
            "current version",
            json!({"v": 1, "chunk_id": imported_new.to_string(),
            "lifecycle": {"supersedes": imported_old.to_string()}}),
        ),
    ]);
    assert!(import_omf(
        store,
        &conflict_scope,
        &conflict_doc,
        ImportOptions::default()
    )
    .await
    .is_err());
    assert_eq!(store.stats(&conflict_scope).await.unwrap().total_chunks, 2);
    assert_eq!(
        store
            .metadata()
            .get(&conflict_scope, &current)
            .unwrap()
            .unwrap()
            .lifecycle
            .supersedes,
        Some(orig)
    );
}

#[tokio::test]
async fn restores_deleted_preserves_null_retention_and_reimports_hidden_idempotently() {
    let (server, _tmp) = test_server().await;
    let store = server.store().as_persistent().unwrap();

    // 1. Deleted content is restored instead of skipped as a duplicate.
    let restore = tenant("restore");
    let id = store
        .add(MemoryChunk::new(
            restore.clone(),
            "recover this memory",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    store.delete(&restore, &id).await.unwrap();
    let restore_doc = trusted_doc_with(vec![trusted_item_with(
        "recover this memory",
        json!({"v": 1}),
    )]);
    let preview = preview_omf_import(store, &restore, &restore_doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!((preview.to_import, preview.duplicates), (1, 0));
    let res = import_omf(store, &restore, &restore_doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!((res.imported, res.duplicates), (1, 0));

    // 2. Explicit null retention overrides conversation/trace defaults.
    let null_ret = tenant("null_retention");
    let null_doc = trusted_doc_with(vec![trusted_item_with(
        "Trace: cargo test returned zero after cache key repair.",
        json!({"v": 1, "chunk_type": "trace", "ingestion_mode": "conversation",
            "lifecycle": {"expires_at_ms": null, "review_after_ms": null}}),
    )]);
    assert_eq!(
        import_omf(store, &null_ret, &null_doc, ImportOptions::default())
            .await
            .unwrap()
            .imported,
        1
    );
    let rows = store.metadata().list(&null_ret, 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].lifecycle.expires_at_ms, None);
    assert_eq!(rows[0].lifecycle.review_after_ms, None);

    // 3. History and expired rows reimport idempotently.
    let hidden = tenant("history_reimport");
    let hidden_doc = trusted_doc_with(vec![
        trusted_item_with(
            "history memory",
            json!({"v": 1, "lifecycle": {"tier": "history"}}),
        ),
        trusted_item_with(
            "expired memory",
            json!({"v": 1, "lifecycle": {"expires_at_ms": 1}}),
        ),
    ]);
    assert_eq!(
        import_omf(store, &hidden, &hidden_doc, ImportOptions::default())
            .await
            .unwrap()
            .imported,
        2
    );
    let second = import_omf(store, &hidden, &hidden_doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!((second.imported, second.duplicates), (0, 2));
}

#[tokio::test]
async fn preserves_same_content_successors_and_reverse_edges() {
    let (server, _tmp) = test_server().await;
    let store = server.store().as_persistent().unwrap();
    let scope = tenant("chain");
    let old = ChunkId::new();
    let new = ChunkId::new();
    let doc = trusted_doc_with(vec![
        trusted_item_with(
            "Same content",
            json!({"v": 1, "chunk_id": old.to_string(),
            "lifecycle": {"status": "superseded", "superseded_by": new.to_string()}}),
        ),
        trusted_item_with("same content", json!({"v": 1, "chunk_id": new.to_string()})),
    ]);
    let result = import_omf(store, &scope, &doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(result.imported, 2);
    let rows = store.metadata().list(&scope, 10, 0).unwrap();
    assert_eq!(rows.len(), 2);
    let previous = rows
        .iter()
        .find(|m| m.status == ChunkStatus::Superseded)
        .unwrap();
    let current = rows
        .iter()
        .find(|m| m.status == ChunkStatus::Final)
        .unwrap();
    assert_eq!(
        previous.lifecycle.superseded_by.as_ref(),
        Some(&current.chunk_id)
    );
    assert_eq!(
        current.lifecycle.supersedes.as_ref(),
        Some(&previous.chunk_id)
    );
}

// -------------------------------------------------------------------------
// Export contract (Track F2).
// -------------------------------------------------------------------------

#[tokio::test]
async fn export_omf_envelope_namespace_ordering_scoping_and_empty_tenant() {
    let (server, _tmp) = test_server().await;
    let ps = server.store().as_persistent().unwrap();

    // 1. Empty tenant emits a well-formed envelope.
    let empty_doc = export_omf(ps, &tenant("empty"), ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(empty_doc.omf, OMF_VERSION);
    assert!(empty_doc.memories.is_empty());
    assert_eq!(empty_doc.source.as_ref().unwrap().app, "memd");

    // 2. Seed two ordered chunks across two projects with non-default lifecycle on the first.
    let r1 = call_tool(
        &server,
        "memory.add",
        json!({
            "tenant_id": "t",
            "text": "fact A",
            "type": "doc",
            "project_id": "p1",
            "tags": ["topic:release"],
        }),
    )
    .await;
    let id1 = ChunkId::parse(parse_result_text(&r1)["chunk_id"].as_str().unwrap()).unwrap();
    ps.update_lifecycle(
        &tenant("t"),
        &id1,
        &LifecycleDelta {
            tier: Some(MemoryTier::Working),
            lifecycle_updated_at_ms: Some(1_800_000_000_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    call_tool(
        &server,
        "memory.add",
        json!({"tenant_id": "t", "text": "fact B", "type": "doc", "project_id": "p2"}),
    )
    .await;

    let doc = export_omf(ps, &tenant("t"), ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(doc.omf, OMF_VERSION);
    assert_eq!(doc.source.as_ref().unwrap().app, "memd");
    // RFC3339 UTC Zulu timestamp ("YYYY-MM-DDTHH:MM:SSZ").
    assert_eq!(doc.exported_at.len(), 20, "{}", doc.exported_at);
    assert!(doc.exported_at.ends_with('Z'));
    assert_eq!(doc.exported_at.chars().nth(4), Some('-'));
    assert_eq!(doc.exported_at.chars().nth(10), Some('T'));

    // Ascending timestamp_created order.
    let contents: Vec<_> = doc.memories.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(contents, vec!["fact A", "fact B"]);

    // Versioned extensions.memd namespace on first item.
    let m = &doc.memories[0];
    assert!(m.tags.iter().any(|t| t == "topic:release"));
    assert!(m.status.is_none(), "Final status should be implicit");
    let ext = m.extensions.get("memd").expect("extensions.memd present");
    assert_eq!(ext["v"].as_u64(), Some(MEMD_EXT_VERSION as u64));
    assert_eq!(ext["chunk_id"].as_str(), Some(id1.to_string().as_str()));
    assert_eq!(ext["project_id"].as_str(), Some("p1"));
    assert_eq!(ext["chunk_type"].as_str(), Some("doc"));
    assert_eq!(ext["ingestion_mode"].as_str(), Some("document"));
    let lc = ext["lifecycle"].as_object().unwrap();
    assert_eq!(lc["status"].as_str(), Some("final"));
    assert_eq!(lc["tier"].as_str(), Some("working"));
    assert_eq!(
        lc["lifecycle_updated_at_ms"].as_i64(),
        Some(1_800_000_000_000)
    );

    // Project scoping filters to p1 only.
    let p1_only = export_omf(
        ps,
        &tenant("t"),
        ExportOptions {
            project_id: Some("p1".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(p1_only.memories.len(), 1);
    assert_eq!(p1_only.memories[0].content, "fact A");
}

#[tokio::test]
async fn export_omf_respects_include_flags_for_superseded_and_lazy_expired() {
    let (server, _tmp) = test_server().await;
    let ps = server.store().as_persistent().unwrap();

    // 1. include_superseded=true default vs false opt-out.
    let first = add_chunk(&server, "t_sup", "original fact").await;
    let replacement = MemoryChunk::new(tenant("t_sup"), "superseding fact", ChunkType::Doc)
        .with_project(ProjectId::none());
    ps.supersede_chunk(&tenant("t_sup"), &first, replacement)
        .await
        .unwrap();
    assert_eq!(
        export_omf(ps, &tenant("t_sup"), ExportOptions::default())
            .await
            .unwrap()
            .memories
            .len(),
        2
    );
    let without_sup = export_omf(
        ps,
        &tenant("t_sup"),
        ExportOptions {
            include_superseded: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(without_sup.memories.len(), 1);
    assert_eq!(without_sup.memories[0].content, "superseding fact");

    // 2. include_expired=false hides lazily-expired rows even before ExpirySweep runs.
    let _live = add_chunk(&server, "t_exp", "live").await;
    let _expired = add_with_expiry(&server, "t_exp", "dead", 1_000).await;
    assert_eq!(
        export_omf(
            ps,
            &tenant("t_exp"),
            ExportOptions {
                include_expired: true,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .memories
        .len(),
        2
    );
    let live_only = export_omf(
        ps,
        &tenant("t_exp"),
        ExportOptions {
            include_expired: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(live_only.memories.len(), 1);
    assert_eq!(live_only.memories[0].content, "live");
}

#[tokio::test]
async fn export_omf_skips_unreadable_segment_payloads() {
    let tmp = tempfile::tempdir().unwrap();
    let config = PersistentStoreConfig {
        data_dir: tmp.path().to_path_buf(),
        segment_max_chunks: 1,
        enable_dense_search: false,
        enable_hybrid_search: false,
        backfill_hnsw_on_startup: false,
        ..Default::default()
    };
    let store = PersistentStore::open(config.clone()).unwrap();
    let tenant_id = tenant("t");
    let missing = store
        .add(MemoryChunk::new(
            tenant_id.clone(),
            "payload whose finalized segment disappears",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    store
        .add(MemoryChunk::new(
            tenant_id.clone(),
            "payload that should still export",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    let meta = store.metadata().get(&tenant_id, &missing).unwrap().unwrap();
    drop(store);

    let reopened = PersistentStore::open(config).unwrap();
    let conn = rusqlite::Connection::open(tmp.path().join("metadata.db")).unwrap();
    conn.execute(
        "UPDATE chunks SET segment_id = ?1 WHERE tenant_id = ?2 AND chunk_id = ?3",
        rusqlite::params![
            (meta.segment_id + 10_000) as i64,
            tenant_id.as_str(),
            missing.to_string()
        ],
    )
    .unwrap();
    drop(conn);

    let doc = export_omf(&reopened, &tenant_id, ExportOptions::default())
        .await
        .expect("export should skip unreadable row");
    let exported: Vec<_> = doc.memories.iter().map(|i| i.content.as_str()).collect();
    assert!(!exported.contains(&"payload whose finalized segment disappears"));
    assert!(exported.contains(&"payload that should still export"));
}

// -------------------------------------------------------------------------
// Import trust gate, dedup, archive filtering, and preview (Tracks F3/F4).
// -------------------------------------------------------------------------

#[tokio::test]
async fn import_omf_semantic_merge_and_unscoped_vs_scoped_isolation() {
    let (server, _tmp) = test_server().await;
    let ps = server.store().as_persistent().unwrap();

    // 1. Semantic merge dedupes case-variants within the same project.
    call_tool(
        &server,
        "memory.add",
        json!({"tenant_id": "t_merge", "text": "fact A", "type": "doc", "project_id": "p1"}),
    )
    .await;
    let doc = make_doc(
        "nanomem",
        vec![
            make_item("FACT A", Some("p1")),
            make_item("fact B", Some("p1")),
        ],
    );
    let res = import_omf(ps, &tenant("t_merge"), &doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        res,
        ImportResult {
            total: 2,
            imported: 1,
            duplicates: 1,
            skipped: 0
        }
    );
    let metas = ps
        .metadata()
        .list_for_export(&tenant("t_merge"), Some("p1"), false)
        .unwrap();
    let texts: Vec<_> = metas
        .iter()
        .map(|m| m.canonical_text.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(metas.len(), 2);
    assert!(texts.contains(&"fact a"));
    assert!(texts.contains(&"fact b"));

    // 2. Unscoped import does not dedupe against a project-scoped row, then dedupes on rerun.
    call_tool(
        &server,
        "memory.add",
        json!({"tenant_id": "t_unscoped", "text": "shared fact", "type": "doc", "project_id": "p1"}),
    )
    .await;
    let unscoped_doc = make_doc("nanomem", vec![make_item("shared fact", None)]);
    let res1 = import_omf(
        ps,
        &tenant("t_unscoped"),
        &unscoped_doc,
        ImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        res1,
        ImportResult {
            total: 1,
            imported: 1,
            duplicates: 0,
            skipped: 0
        }
    );
    let res2 = import_omf(
        ps,
        &tenant("t_unscoped"),
        &unscoped_doc,
        ImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!((res2.imported, res2.duplicates), (0, 1));
}

#[tokio::test]
async fn import_trust_gate_enforces_source_app_and_ext_version() {
    let (server, _tmp) = test_server().await;
    let ps = server.store().as_persistent().unwrap();

    // 1. Untrusted source_app ("nanomem"): hostile lifecycle ignored -> Final / LongTerm.
    let hostile = OmfItem {
        content: "hostile payload".into(),
        extensions: json!({
            "memd": {
                "v": 1,
                "project_id": "p1",
                "lifecycle": {"tier": "history", "status": "expired"}
            }
        }),
        ..Default::default()
    };
    assert_eq!(
        import_omf(
            ps,
            &tenant("t_untrusted"),
            &make_doc("nanomem", vec![hostile]),
            ImportOptions::default(),
        )
        .await
        .unwrap()
        .imported,
        1
    );
    let metas = ps
        .metadata()
        .list_for_export(&tenant("t_untrusted"), Some("p1"), true)
        .unwrap();
    assert_eq!(metas[0].status, ChunkStatus::Final);
    assert_eq!(metas[0].lifecycle.tier, MemoryTier::LongTerm);

    // 2. Trusted source_app ("memd") + matching ext version: honors tier & review_after_ms.
    let trusted = OmfItem {
        content: "trusted payload".into(),
        extensions: json!({
            "memd": {
                "v": 1,
                "project_id": "p1",
                "lifecycle": {"tier": "working", "review_after_ms": 5_000_000i64}
            }
        }),
        ..Default::default()
    };
    assert_eq!(
        import_omf(
            ps,
            &tenant("t_trusted"),
            &make_doc("memd", vec![trusted]),
            ImportOptions::default(),
        )
        .await
        .unwrap()
        .imported,
        1
    );
    let metas = ps
        .metadata()
        .list_for_export(&tenant("t_trusted"), Some("p1"), false)
        .unwrap();
    assert_eq!(metas[0].lifecycle.tier, MemoryTier::Working);
    assert_eq!(metas[0].lifecycle.review_after_ms, Some(5_000_000));

    // 3. Trusted source_app ("memd") + mismatched future ext version: falls back to defaults.
    let future_claim = OmfItem {
        content: "future payload".into(),
        extensions: json!({
            "memd": {
                "v": 999,
                "project_id": "p1",
                "lifecycle": {"tier": "galaxy_brain"}
            }
        }),
        ..Default::default()
    };
    assert_eq!(
        import_omf(
            ps,
            &tenant("t_future"),
            &make_doc("memd", vec![future_claim]),
            ImportOptions::default(),
        )
        .await
        .unwrap()
        .imported,
        1
    );
    let metas = ps
        .metadata()
        .list_for_export(&tenant("t_future"), Some("p1"), false)
        .unwrap();
    assert_eq!(metas[0].lifecycle.tier, MemoryTier::LongTerm);
    assert_eq!(metas[0].status, ChunkStatus::Final);
}

#[tokio::test]
async fn import_skips_archived_items_when_include_archived_false() {
    let (server, _tmp) = test_server().await;
    let active = make_item("keep me", Some("p1"));
    let archived = OmfItem {
        status: Some("archived".into()),
        ..make_item("drop me", Some("p1"))
    };
    let doc = make_doc("nanomem", vec![active, archived]);
    let ps = server.store().as_persistent().unwrap();
    let res = import_omf(
        ps,
        &tenant("t"),
        &doc,
        ImportOptions {
            include_archived: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        res,
        ImportResult {
            total: 2,
            imported: 1,
            duplicates: 0,
            skipped: 1
        }
    );
}

#[tokio::test]
async fn import_fuzzy_dedup_catches_near_duplicates_over_threshold() {
    let (server, _tmp) = test_server().await;
    call_tool(
        &server,
        "memory.add",
        json!({"tenant_id": "t", "text": "release freeze begins Thursday afternoon", "type": "doc", "project_id": "p1"}),
    )
    .await;

    let doc = make_doc(
        "nanomem",
        vec![
            make_item("release freeze starts Thursday afternoon", Some("p1")),
            make_item("pizza is on Friday", Some("p1")),
        ],
    );
    let ps = server.store().as_persistent().unwrap();
    let res = import_omf(
        ps,
        &tenant("t"),
        &doc,
        ImportOptions {
            include_archived: true,
            fuzzy_threshold: Some(0.6),
        },
    )
    .await
    .unwrap();
    assert_eq!((res.imported, res.duplicates), (1, 1));
}

#[tokio::test]
async fn preview_omf_returns_counts_without_writing_and_separates_underscore_project() {
    let (server, _tmp) = test_server().await;
    let ps = server.store().as_persistent().unwrap();

    // 1. Preview returns counts without mutating store.
    call_tool(
        &server,
        "memory.add",
        json!({"tenant_id": "t_prev", "text": "fact A", "type": "doc", "project_id": "p1"}),
    )
    .await;
    let doc = make_doc(
        "nanomem",
        vec![
            make_item("fact A", Some("p1")),
            make_item("fact B", Some("p1")),
        ],
    );
    let preview = preview_omf_import(ps, &tenant("t_prev"), &doc, ImportOptions::default())
        .await
        .unwrap();
    let mut expected_by_project = BTreeMap::new();
    expected_by_project.insert("p1".to_string(), 1usize);
    assert_eq!(
        preview,
        PreviewResult {
            total: 2,
            to_import: 1,
            duplicates: 1,
            filtered: 0,
            unscoped: 0,
            by_project: expected_by_project,
        }
    );
    assert_eq!(
        ps.metadata()
            .list_for_export(&tenant("t_prev"), Some("p1"), false)
            .unwrap()
            .len(),
        1
    );

    // 2. Real project "_" stays distinct from None-project `unscoped`.
    let underscore_doc = make_doc(
        "nanomem",
        vec![
            make_item("in real underscore", Some("_")),
            make_item("no project at all", None),
            make_item("also unscoped", None),
        ],
    );
    let prev2 = preview_omf_import(
        ps,
        &tenant("t_under"),
        &underscore_doc,
        ImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!((prev2.total, prev2.to_import, prev2.unscoped), (3, 3, 2));
    assert_eq!(prev2.by_project.get("_").copied(), Some(1));
}

// -------------------------------------------------------------------------
// Supersession graph roundtrip, partial export, untrusted isolation, and
// pre-flight graph invariant rejection.
// -------------------------------------------------------------------------

#[tokio::test]
async fn import_omf_roundtrips_supersession_chain() {
    let (src_server, _src_tmp) = test_server().await;
    let src_ps = src_server.store().as_persistent().unwrap();

    let a_id = add_chunk(&src_server, "src", "revision A").await;
    let b_id = src_ps
        .supersede_chunk(
            &tenant("src"),
            &a_id,
            MemoryChunk::new(tenant("src"), "revision B", ChunkType::Doc)
                .with_project(ProjectId::none()),
        )
        .await
        .unwrap();
    let c_id = src_ps
        .supersede_chunk(
            &tenant("src"),
            &b_id,
            MemoryChunk::new(tenant("src"), "revision C", ChunkType::Doc)
                .with_project(ProjectId::none()),
        )
        .await
        .unwrap();

    let src_a = src_ps
        .metadata()
        .get(&tenant("src"), &a_id)
        .unwrap()
        .unwrap();
    let src_b = src_ps
        .metadata()
        .get(&tenant("src"), &b_id)
        .unwrap()
        .unwrap();
    assert_eq!(src_a.lifecycle.superseded_by.as_ref(), Some(&b_id));
    assert_eq!(src_b.lifecycle.supersedes.as_ref(), Some(&a_id));
    assert_eq!(src_b.lifecycle.superseded_by.as_ref(), Some(&c_id));

    let doc = export_omf(src_ps, &tenant("src"), ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(doc.memories.len(), 3);

    let (dst_server, _dst_tmp) = test_server().await;
    let dst_ps = dst_server.store().as_persistent().unwrap();
    let res = import_omf(dst_ps, &tenant("dst"), &doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        res,
        ImportResult {
            total: 3,
            imported: 3,
            duplicates: 0,
            skipped: 0
        }
    );

    let mut by_text: HashMap<String, ChunkMetadata> = HashMap::new();
    for meta in dst_ps
        .metadata()
        .list_for_export(&tenant("dst"), None, true)
        .unwrap()
    {
        let chunk = <PersistentStore as Store>::get(dst_ps, &tenant("dst"), &meta.chunk_id)
            .await
            .unwrap()
            .unwrap();
        by_text.insert(chunk.text, meta);
    }
    let dst_a = by_text.remove("revision A").unwrap();
    let dst_b = by_text.remove("revision B").unwrap();
    let dst_c = by_text.remove("revision C").unwrap();

    assert_eq!(
        dst_a.lifecycle.superseded_by.as_ref(),
        Some(&dst_b.chunk_id)
    );
    assert_eq!(dst_b.lifecycle.supersedes.as_ref(), Some(&dst_a.chunk_id));
    assert_eq!(
        dst_b.lifecycle.superseded_by.as_ref(),
        Some(&dst_c.chunk_id)
    );
    assert_eq!(dst_c.lifecycle.supersedes.as_ref(), Some(&dst_b.chunk_id));
    assert!(dst_c.lifecycle.superseded_by.is_none());
    assert!(dst_a.lifecycle.supersedes.is_none());
    assert_eq!(dst_a.status, ChunkStatus::Superseded);
    assert_eq!(dst_b.status, ChunkStatus::Superseded);
    assert_eq!(dst_c.status, ChunkStatus::Final);
}

#[tokio::test]
async fn import_omf_drops_edges_with_missing_sides_on_partial_export() {
    let (src_server, _src_tmp) = test_server().await;
    let src_ps = src_server.store().as_persistent().unwrap();

    let a_id = add_chunk(&src_server, "src", "original").await;
    src_ps
        .supersede_chunk(
            &tenant("src"),
            &a_id,
            MemoryChunk::new(tenant("src"), "replacement", ChunkType::Doc)
                .with_project(ProjectId::none()),
        )
        .await
        .unwrap();

    let doc = export_omf(
        src_ps,
        &tenant("src"),
        ExportOptions {
            include_superseded: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(doc.memories.len(), 1);

    let (dst_server, _dst_tmp) = test_server().await;
    let dst_ps = dst_server.store().as_persistent().unwrap();
    assert_eq!(
        import_omf(dst_ps, &tenant("dst"), &doc, ImportOptions::default())
            .await
            .unwrap()
            .imported,
        1
    );

    let rows = dst_ps
        .metadata()
        .list_for_export(&tenant("dst"), None, true)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].lifecycle.supersedes.is_none());
    assert!(rows[0].lifecycle.superseded_by.is_none());
}

#[tokio::test]
async fn import_omf_does_not_reconstruct_supersession_for_untrusted_source() {
    let a_src = ChunkId::new().to_string();
    let b_src = ChunkId::new().to_string();
    let mk_item =
        |text: &str, src_id: &str, supersedes: Option<&str>, superseded_by: Option<&str>| OmfItem {
            content: text.to_string(),
            extensions: json!({
                "memd": {
                    "v": MEMD_EXT_VERSION,
                    "chunk_id": src_id,
                    "project_id": null,
                    "chunk_type": "doc",
                    "ingestion_mode": "document",
                    "lifecycle": {
                        "status": "final",
                        "tier": "long_term",
                        "supersedes": supersedes,
                        "superseded_by": superseded_by,
                    },
                },
            }),
            ..Default::default()
        };
    let doc = make_doc(
        "nanomem",
        vec![
            mk_item("older", &a_src, None, Some(&b_src)),
            mk_item("newer", &b_src, Some(&a_src), None),
        ],
    );

    let (dst_server, _dst_tmp) = test_server().await;
    let dst_ps = dst_server.store().as_persistent().unwrap();
    assert_eq!(
        import_omf(dst_ps, &tenant("dst"), &doc, ImportOptions::default())
            .await
            .unwrap()
            .imported,
        2
    );
    let rows = dst_ps
        .metadata()
        .list_for_export(&tenant("dst"), None, true)
        .unwrap();
    assert_eq!(rows.len(), 2);
    for r in &rows {
        assert!(r.lifecycle.supersedes.is_none());
        assert!(r.lifecycle.superseded_by.is_none());
        assert_eq!(r.status, ChunkStatus::Final);
    }
}

#[tokio::test]
async fn import_omf_rejects_forked_graph_and_duplicate_source_chunk_ids_before_any_write() {
    let (dst_server, _dst_tmp) = test_server().await;
    let dst_ps = dst_server.store().as_persistent().unwrap();

    // 1. Forked supersession graph (B and C both supersede A).
    let (a, b, c) = (
        ChunkId::new().to_string(),
        ChunkId::new().to_string(),
        ChunkId::new().to_string(),
    );
    let forked = trusted_doc_with(vec![
        trusted_item_with("A", json!({"v": MEMD_EXT_VERSION, "chunk_id": a})),
        trusted_item_with(
            "B",
            json!({"v": MEMD_EXT_VERSION, "chunk_id": b, "lifecycle": {"supersedes": a}}),
        ),
        trusted_item_with(
            "C",
            json!({"v": MEMD_EXT_VERSION, "chunk_id": c, "lifecycle": {"supersedes": a}}),
        ),
    ]);
    let fork_err = import_omf(dst_ps, &tenant("fork"), &forked, ImportOptions::default())
        .await
        .expect_err("forked supersession must fail-closed");
    let msg = fork_err.to_string();
    assert!(
        msg.contains("forks") || msg.contains("multiple successors"),
        "{msg}"
    );
    assert!(dst_ps
        .metadata()
        .list_for_export(&tenant("fork"), None, true)
        .unwrap()
        .is_empty());

    // 2. Duplicate source chunk_ids.
    let same = ChunkId::new().to_string();
    let dup = trusted_doc_with(vec![
        trusted_item_with("first", json!({"v": MEMD_EXT_VERSION, "chunk_id": same})),
        trusted_item_with("second", json!({"v": MEMD_EXT_VERSION, "chunk_id": same})),
    ]);
    let dup_err = import_omf(dst_ps, &tenant("dup"), &dup, ImportOptions::default())
        .await
        .expect_err("duplicate source chunk_ids must fail-closed");
    assert!(dup_err.to_string().contains("duplicates"), "{dup_err}");
    assert!(dst_ps
        .metadata()
        .list_for_export(&tenant("dup"), None, true)
        .unwrap()
        .is_empty());
}

// -------------------------------------------------------------------------
// Preview <-> import parity harness (18 fail-closed branches + ordering,
// count, and fuzzy-threshold parity).
// -------------------------------------------------------------------------

fn fail_closed_parity_cases() -> Vec<(&'static str, OmfDocument)> {
    let valid_uuid_a = "019dab00-0000-7000-8000-000000000001";
    let valid_uuid_b = "019dab00-0000-7000-8000-000000000002";
    let valid_uuid_c = "019dab00-0000-7000-8000-000000000003";
    vec![
        ("unsupported_omf_envelope_version", {
            let mut doc =
                trusted_doc_with(vec![trusted_item_with("x", json!({"v": MEMD_EXT_VERSION}))]);
            doc.omf = "9.9".to_string();
            doc
        }),
        (
            "empty_content",
            trusted_doc_with(vec![OmfItem {
                content: "   \n\t".to_string(),
                extensions: json!({ "memd": {"v": MEMD_EXT_VERSION} }),
                ..Default::default()
            }]),
        ),
        (
            "chunk_id_not_uuid",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "chunk_id": "not-a-uuid"}),
            )]),
        ),
        (
            "chunk_id_not_string",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "chunk_id": 42}),
            )]),
        ),
        (
            "duplicate_chunk_ids",
            trusted_doc_with(vec![
                trusted_item_with(
                    "a",
                    json!({"v": MEMD_EXT_VERSION, "chunk_id": valid_uuid_a}),
                ),
                trusted_item_with(
                    "b",
                    json!({"v": MEMD_EXT_VERSION, "chunk_id": valid_uuid_a}),
                ),
            ]),
        ),
        (
            "supersedes_not_uuid",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({
                    "v": MEMD_EXT_VERSION,
                    "chunk_id": valid_uuid_a,
                    "lifecycle": {"supersedes": "nope"},
                }),
            )]),
        ),
        (
            "supersedes_not_string",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({
                    "v": MEMD_EXT_VERSION,
                    "chunk_id": valid_uuid_a,
                    "lifecycle": {"supersedes": 7},
                }),
            )]),
        ),
        (
            "superseded_by_not_uuid",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({
                    "v": MEMD_EXT_VERSION,
                    "chunk_id": valid_uuid_a,
                    "lifecycle": {"superseded_by": "nope"},
                }),
            )]),
        ),
        (
            "superseded_by_not_string",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({
                    "v": MEMD_EXT_VERSION,
                    "chunk_id": valid_uuid_a,
                    "lifecycle": {"superseded_by": true},
                }),
            )]),
        ),
        (
            "forked_supersedes_graph",
            trusted_doc_with(vec![
                trusted_item_with(
                    "a",
                    json!({
                        "v": MEMD_EXT_VERSION,
                        "chunk_id": valid_uuid_a,
                        "lifecycle": {"supersedes": valid_uuid_b},
                    }),
                ),
                trusted_item_with(
                    "b",
                    json!({
                        "v": MEMD_EXT_VERSION,
                        "chunk_id": valid_uuid_c,
                        "lifecycle": {"supersedes": valid_uuid_b},
                    }),
                ),
            ]),
        ),
        (
            "lifecycle_not_object",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "lifecycle": "not an object"}),
            )]),
        ),
        (
            "tier_unknown",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "lifecycle": {"tier": "cold_storage"}}),
            )]),
        ),
        (
            "tier_not_string",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "lifecycle": {"tier": 42}}),
            )]),
        ),
        (
            "status_unknown",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "lifecycle": {"status": "limbo"}}),
            )]),
        ),
        (
            "status_not_string",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "lifecycle": {"status": 1}}),
            )]),
        ),
        (
            "review_after_ms_not_integer",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "lifecycle": {"review_after_ms": "soon"}}),
            )]),
        ),
        (
            "expires_at_ms_not_integer",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "lifecycle": {"expires_at_ms": "later"}}),
            )]),
        ),
        (
            "lifecycle_updated_at_ms_not_integer",
            trusted_doc_with(vec![trusted_item_with(
                "x",
                json!({"v": MEMD_EXT_VERSION, "lifecycle": {"lifecycle_updated_at_ms": "now"}}),
            )]),
        ),
    ]
}

#[tokio::test]
async fn preview_and_import_fail_closed_in_lockstep_on_all_malformed_inputs() {
    for (label, doc) in fail_closed_parity_cases() {
        let (dst_server, _dst_tmp) = test_server().await;
        let dst_ps = dst_server.store().as_persistent().unwrap();

        let preview_res =
            preview_omf_import(dst_ps, &tenant("dst"), &doc, ImportOptions::default()).await;
        let import_res = import_omf(dst_ps, &tenant("dst"), &doc, ImportOptions::default()).await;

        let preview_err = preview_res
            .as_ref()
            .err()
            .unwrap_or_else(|| panic!("[{label}] preview unexpectedly succeeded: {preview_res:?}"));
        let import_err = import_res
            .as_ref()
            .err()
            .unwrap_or_else(|| panic!("[{label}] import unexpectedly succeeded: {import_res:?}"));
        assert!(
            matches!(preview_err, MemdError::ValidationError(_)),
            "[{label}] preview error must be ValidationError, got: {preview_err:?}"
        );
        assert!(
            matches!(import_err, MemdError::ValidationError(_)),
            "[{label}] import error must be ValidationError, got: {import_err:?}"
        );
        assert_eq!(
            preview_err.to_string(),
            import_err.to_string(),
            "[{label}] preview and import error messages diverged"
        );
        assert!(
            dst_ps
                .metadata()
                .list_for_export(&tenant("dst"), None, true)
                .unwrap()
                .is_empty(),
            "[{label}] malformed input must write zero rows"
        );
    }
}

#[tokio::test]
async fn preview_and_import_agree_when_filter_short_circuits_and_reject_bad_duplicate() {
    let (dst_server, _dst_tmp) = test_server().await;
    let dst_ps = dst_server.store().as_persistent().unwrap();

    // 1. Archived item filtered before strict lifecycle parse succeeds cleanly on both paths.
    let doc_archived = trusted_doc_with(vec![OmfItem {
        content: "archived x".to_string(),
        status: Some("archived".to_string()),
        extensions: json!({
            "memd": { "v": MEMD_EXT_VERSION, "lifecycle": {"tier": "cold_storage"} }
        }),
        ..Default::default()
    }]);
    let opts = ImportOptions {
        include_archived: false,
        fuzzy_threshold: None,
    };
    let preview = preview_omf_import(dst_ps, &tenant("arch"), &doc_archived, opts.clone())
        .await
        .unwrap();
    let import = import_omf(dst_ps, &tenant("arch"), &doc_archived, opts)
        .await
        .unwrap();
    assert_eq!((preview.filtered, preview.to_import), (1, 0));
    assert_eq!((import.skipped, import.imported), (1, 0));

    // 2. Duplicate content still fails closed on malformed trusted lifecycle on both paths.
    let dup_t = tenant("dup_bad");
    dst_ps
        .add_chunk_with_lifecycle(
            MemoryChunk::new(dup_t.clone(), "already here", ChunkType::Doc),
            LifecycleDelta::default(),
        )
        .await
        .unwrap();
    let bad_dup = trusted_doc_with(vec![trusted_item_with(
        "already here",
        json!({ "v": MEMD_EXT_VERSION, "lifecycle": {"tier": "cold_storage"} }),
    )]);
    assert!(
        preview_omf_import(dst_ps, &dup_t, &bad_dup, ImportOptions::default())
            .await
            .is_err()
    );
    assert!(
        import_omf(dst_ps, &dup_t, &bad_dup, ImportOptions::default())
            .await
            .is_err()
    );
    assert_eq!(dst_ps.stats(&dup_t).await.unwrap().active_chunks, 1);
}

#[tokio::test]
async fn preview_and_import_agree_on_counts_for_trusted_and_untrusted_docs() {
    // 1. Untrusted mixed doc (duplicate + new + filtered archived).
    let (server, _tmp) = test_server().await;
    let ps = server.store().as_persistent().unwrap();
    call_tool(
        &server,
        "memory.add",
        json!({"tenant_id": "t", "text": "fact A", "type": "doc", "project_id": "p1"}),
    )
    .await;
    let mixed = make_doc(
        "nanomem",
        vec![
            make_item("fact A", Some("p1")),
            make_item("fact B", Some("p2")),
            OmfItem {
                status: Some("archived".into()),
                ..make_item("dropped", Some("p1"))
            },
        ],
    );
    let opts = ImportOptions {
        include_archived: false,
        fuzzy_threshold: None,
    };
    let prev = preview_omf_import(ps, &tenant("t"), &mixed, opts.clone())
        .await
        .unwrap();
    let act = import_omf(ps, &tenant("t"), &mixed, opts).await.unwrap();
    assert_eq!(
        (prev.total, prev.to_import, prev.duplicates, prev.filtered),
        (act.total, act.imported, act.duplicates, act.skipped)
    );

    // 2. Trusted exported doc (scoped + unscoped) on a cold destination.
    let (src_server, _src_tmp) = test_server().await;
    let src_ps = src_server.store().as_persistent().unwrap();
    let src_t = tenant("src");
    src_ps
        .add_chunk_with_lifecycle(
            MemoryChunk::new(src_t.clone(), "project_scoped_content", ChunkType::Doc)
                .with_project(ProjectId::new(Some("p".to_string()))),
            LifecycleDelta::default(),
        )
        .await
        .unwrap();
    src_ps
        .add_chunk_with_lifecycle(
            MemoryChunk::new(src_t.clone(), "unscoped_content", ChunkType::Doc),
            LifecycleDelta::default(),
        )
        .await
        .unwrap();
    let exported = export_omf(src_ps, &src_t, ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(exported.memories.len(), 2);
    assert_eq!(exported.source.as_ref().unwrap().app, "memd");

    let (dst_server, _dst_tmp) = test_server().await;
    let dst_ps = dst_server.store().as_persistent().unwrap();
    let p_trusted = preview_omf_import(dst_ps, &tenant("dst"), &exported, ImportOptions::default())
        .await
        .unwrap();
    let r_trusted = import_omf(dst_ps, &tenant("dst"), &exported, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        (p_trusted.total, p_trusted.to_import, p_trusted.duplicates),
        (r_trusted.total, r_trusted.imported, r_trusted.duplicates)
    );
}

#[tokio::test]
async fn preview_and_import_agree_under_fuzzy_threshold_match() {
    let seed_text = "Release freeze begins Thursday.";
    let doc = make_doc(
        "nanomem",
        vec![OmfItem {
            content: "Release freeze begins on Thursday.".into(),
            ..Default::default()
        }],
    );

    // Fuzzy threshold 0.80 catches near-duplicate identically on preview and import.
    let (s1, _t1) = test_server().await;
    let ps1 = s1.store().as_persistent().unwrap();
    ps1.add_chunk_with_lifecycle(
        MemoryChunk::new(tenant("dst"), seed_text, ChunkType::Doc),
        LifecycleDelta::default(),
    )
    .await
    .unwrap();
    let fuzzy_opts = ImportOptions {
        include_archived: true,
        fuzzy_threshold: Some(0.80),
    };
    let prev_fuzzy = preview_omf_import(ps1, &tenant("dst"), &doc, fuzzy_opts.clone())
        .await
        .unwrap();
    let real_fuzzy = import_omf(ps1, &tenant("dst"), &doc, fuzzy_opts)
        .await
        .unwrap();
    assert_eq!(
        (
            prev_fuzzy.total,
            prev_fuzzy.duplicates,
            prev_fuzzy.to_import
        ),
        (1, 1, 0)
    );
    assert_eq!(
        (real_fuzzy.total, real_fuzzy.duplicates, real_fuzzy.imported),
        (1, 1, 0)
    );

    // Without fuzzy threshold, both paths treat the near-duplicate as new.
    let (s2, _t2) = test_server().await;
    let ps2 = s2.store().as_persistent().unwrap();
    ps2.add_chunk_with_lifecycle(
        MemoryChunk::new(tenant("dst"), seed_text, ChunkType::Doc),
        LifecycleDelta::default(),
    )
    .await
    .unwrap();
    let prev_plain = preview_omf_import(ps2, &tenant("dst"), &doc, ImportOptions::default())
        .await
        .unwrap();
    let real_plain = import_omf(ps2, &tenant("dst"), &doc, ImportOptions::default())
        .await
        .unwrap();
    assert_eq!((prev_plain.duplicates, prev_plain.to_import), (0, 1));
    assert_eq!((real_plain.duplicates, real_plain.imported), (0, 1));
}

// -------------------------------------------------------------------------
// CLI markdown export, CLI OMF export/import, and MCP roundtrip (G3/F5/F6).
// -------------------------------------------------------------------------

#[tokio::test]
async fn cli_export_markdown_writes_paginated_tree_and_refuses_in_data_dir_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let store = persistent_store(tmp.path()).await;

    for i in 0..25 {
        store
            .add(
                MemoryChunk::new(tenant("t"), format!("chunk-{i:02}"), ChunkType::Doc)
                    .with_project(ProjectId::new(Some("p1"))),
            )
            .await
            .unwrap();
    }
    store
        .add(
            MemoryChunk::new(tenant("t"), "gamma", ChunkType::Doc)
                .with_project(ProjectId::new(Some("p2"))),
        )
        .await
        .unwrap();

    // Happy-path tree export.
    let outdir = tempfile::tempdir().unwrap();
    memd::cli::run_cli(
        store.as_ref(),
        None,
        memd::cli::CliCommand::ExportMarkdown {
            tenant_id: Some("t".to_string()),
            outdir: outdir.path().to_path_buf(),
            project_id: None,
            include_history: false,
            data_dir: Some(tmp.path().to_path_buf()),
        },
    )
    .await
    .expect("export-markdown succeeds");

    let written = walk_md_files(outdir.path());
    assert!(!written.is_empty());
    let mut joined = String::new();
    for path in &written {
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.starts_with("---\n"), "{}", path.display());
        assert!(content.contains("hash:"), "{}", path.display());
        joined.push_str(&content);
    }
    let all_paths: Vec<String> = written.iter().map(|p| p.display().to_string()).collect();
    assert!(all_paths.iter().any(|s| s.contains("by_project/p1/doc.md")));
    assert!(all_paths.iter().any(|s| s.contains("by_project/p2/doc.md")));
    for i in 0..25 {
        assert!(joined.contains(&format!("chunk-{i:02}")));
    }

    // Containment guards: refuse outdir inside data_dir (direct and via `..` traversal).
    let direct_bad = tmp.path().join("nested").join("would_corrupt");
    let mut traversal_bad = tmp.path().to_path_buf();
    traversal_bad.push("..");
    traversal_bad.push(tmp.path().file_name().unwrap());
    traversal_bad.push("also_bad");

    for bad_outdir in [&direct_bad, &traversal_bad] {
        let err = memd::cli::run_cli(
            store.as_ref(),
            None,
            memd::cli::CliCommand::ExportMarkdown {
                tenant_id: Some("t".to_string()),
                outdir: bad_outdir.clone(),
                project_id: None,
                include_history: false,
                data_dir: Some(tmp.path().to_path_buf()),
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, MemdError::ValidationError(_)),
            "expected ValidationError for {}: {err:?}",
            bad_outdir.display()
        );
    }
    assert!(!direct_bad.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn cli_export_markdown_refuses_pre_existing_symlink_inside_outdir() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let store = persistent_store(tmp.path()).await;
    store
        .add(
            MemoryChunk::new(tenant("t"), "a seeded fact", ChunkType::Doc)
                .with_project(ProjectId::new(None::<String>)),
        )
        .await
        .unwrap();

    let outdir = tmp.path().join("outdir");
    let victim_dir = tmp.path().join("victim");
    let guard_data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&outdir).unwrap();
    std::fs::create_dir_all(&victim_dir).unwrap();
    std::fs::create_dir_all(&guard_data_dir).unwrap();
    symlink(&victim_dir, outdir.join("no_project")).unwrap();

    let err = memd::cli::run_cli(
        store.as_ref(),
        None,
        memd::cli::CliCommand::ExportMarkdown {
            tenant_id: Some("t".to_string()),
            outdir,
            project_id: None,
            include_history: false,
            data_dir: Some(guard_data_dir),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, MemdError::ValidationError(_)));
    assert!(walk_md_files(&victim_dir).is_empty());
}

#[tokio::test]
async fn cli_export_and_import_omf_file_stdout_dry_run_and_malformed_json() {
    let tmp = tempfile::tempdir().unwrap();
    let store = persistent_store(tmp.path()).await;
    let tenant_manager = memd::store::TenantManager::new(tmp.path().to_path_buf());

    // 1. Export to file and stdout.
    store
        .add(MemoryChunk::new(
            tenant("t_exp"),
            "cli exported fact",
            ChunkType::Doc,
        ))
        .await
        .unwrap();
    let out_path = tmp.path().join("export.omf.json");
    memd::cli::run_cli(
        store.as_ref(),
        None,
        memd::cli::CliCommand::ExportOmf {
            tenant_id: Some("t_exp".to_string()),
            project_id: None,
            output: Some(out_path.clone()),
            include_history: false,
            include_superseded: true,
            include_expired: true,
        },
    )
    .await
    .unwrap();
    let doc: OmfDocument =
        serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
    assert_eq!(doc.omf, OMF_VERSION);
    assert_eq!(doc.memories.len(), 1);
    assert_eq!(doc.memories[0].content, "cli exported fact");

    memd::cli::run_cli(
        store.as_ref(),
        None,
        memd::cli::CliCommand::ExportOmf {
            tenant_id: Some("t_exp".to_string()),
            project_id: None,
            output: None,
            include_history: false,
            include_superseded: true,
            include_expired: true,
        },
    )
    .await
    .unwrap();

    // 2. Dry-run import writes nothing and does NOT create tenant directory.
    let import_doc = make_doc(
        "nanomem",
        vec![
            make_item("cli imported A", Some("p1")),
            make_item("cli imported B", Some("p1")),
        ],
    );
    let input_path = tmp.path().join("import.omf.json");
    std::fs::write(
        &input_path,
        serde_json::to_string_pretty(&import_doc).unwrap(),
    )
    .unwrap();
    let preview_tenant_dir = tmp.path().join("tenants").join("preview_tenant");
    assert!(!preview_tenant_dir.exists());

    memd::cli::run_cli(
        store.as_ref(),
        Some(&tenant_manager),
        memd::cli::CliCommand::ImportOmf {
            tenant_id: Some("preview_tenant".to_string()),
            input: Some(input_path.clone()),
            include_archived: true,
            fuzzy_threshold: None,
            dry_run: true,
            warm: memd::cli::WarmMode::Off,
        },
    )
    .await
    .unwrap();
    assert!(!preview_tenant_dir.exists());
    assert!(store
        .metadata()
        .list_for_export(&tenant("preview_tenant"), None, false)
        .unwrap()
        .is_empty());

    // 3. Real import writes both chunks under p1.
    memd::cli::run_cli(
        store.as_ref(),
        None,
        memd::cli::CliCommand::ImportOmf {
            tenant_id: Some("t_imp".to_string()),
            input: Some(input_path),
            include_archived: true,
            fuzzy_threshold: None,
            dry_run: false,
            warm: memd::cli::WarmMode::Off,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        store
            .metadata()
            .list_for_export(&tenant("t_imp"), Some("p1"), false)
            .unwrap()
            .len(),
        2
    );

    // 4. Malformed JSON fails with ValidationError.
    let bad_path = tmp.path().join("bad.omf.json");
    std::fs::write(&bad_path, "{not json").unwrap();
    let err = memd::cli::run_cli(
        store.as_ref(),
        None,
        memd::cli::CliCommand::ImportOmf {
            tenant_id: Some("t_imp".to_string()),
            input: Some(bad_path),
            include_archived: true,
            fuzzy_threshold: None,
            dry_run: true,
            warm: memd::cli::WarmMode::Off,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, MemdError::ValidationError(_)));
}

#[tokio::test]
async fn mcp_omf_export_preview_import_roundtrip_and_idempotency() {
    let (server1, _tmp1) = test_server().await;
    let ps1 = server1.store().as_persistent().unwrap();

    let mut ids = Vec::new();
    for (text, proj) in [("alpha", "p1"), ("beta", "p1"), ("gamma", "p2")] {
        let r = call_tool(
            &server1,
            "memory.add",
            json!({"tenant_id": "t", "text": text, "type": "doc", "project_id": proj}),
        )
        .await;
        ids.push(ChunkId::parse(parse_result_text(&r)["chunk_id"].as_str().unwrap()).unwrap());
    }
    ps1.update_lifecycle(
        &tenant("t"),
        &ids[0],
        &LifecycleDelta {
            tier: Some(MemoryTier::Working),
            lifecycle_updated_at_ms: Some(1_900_000_000_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let export_body = parse_result_text(
        &call_tool(&server1, "memory.export_omf", json!({"tenant_id": "t"})).await,
    );
    let doc_value = &export_body["document"];
    assert_eq!(doc_value["omf"].as_str(), Some(OMF_VERSION));
    assert_eq!(doc_value["memories"].as_array().unwrap().len(), 3);

    // Preview on fresh server2 writes nothing.
    let (server2, _tmp2) = test_server().await;
    let ps2 = server2.store().as_persistent().unwrap();
    let preview = parse_result_text(
        &call_tool(
            &server2,
            "memory.preview_omf_import",
            json!({"tenant_id": "t", "document": doc_value}),
        )
        .await,
    );
    assert_eq!(
        (
            preview["total"].as_u64(),
            preview["to_import"].as_u64(),
            preview["duplicates"].as_u64()
        ),
        (Some(3), Some(3), Some(0))
    );
    assert!(ps2
        .metadata()
        .list_for_export(&tenant("t"), None, false)
        .unwrap()
        .is_empty());

    // First import lands 3 chunks and preserves trusted Working tier on "alpha".
    let first = parse_result_text(
        &call_tool(
            &server2,
            "memory.import_omf",
            json!({"tenant_id": "t", "document": doc_value}),
        )
        .await,
    );
    assert_eq!(
        (
            first["total"].as_u64(),
            first["imported"].as_u64(),
            first["duplicates"].as_u64()
        ),
        (Some(3), Some(3), Some(0))
    );
    let metas = ps2
        .metadata()
        .list_for_export(&tenant("t"), None, false)
        .unwrap();
    assert_eq!(metas.len(), 3);
    let alpha_meta = metas
        .iter()
        .find(|m| m.canonical_text.as_deref() == Some("alpha"))
        .expect("alpha present on server2");
    assert_eq!(alpha_meta.lifecycle.tier, MemoryTier::Working);

    // Second import is idempotent (0 imported, 3 duplicates).
    let second = parse_result_text(
        &call_tool(
            &server2,
            "memory.import_omf",
            json!({"tenant_id": "t", "document": doc_value}),
        )
        .await,
    );
    assert_eq!(
        (second["imported"].as_u64(), second["duplicates"].as_u64()),
        (Some(0), Some(3))
    );
}
