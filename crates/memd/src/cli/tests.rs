use super::args::parse_chunk_type;
use super::paths::{discover_project_data_dir_from, resolve_export_markdown_data_dirs_from};
use super::*;
use crate::store::metadata::MetadataStore;
use crate::store::persistent::{PersistentStore, PersistentStoreConfig};
use crate::store::MemoryStore;
use crate::types::{ChunkStatus, ChunkType, LifecycleDelta, MemoryChunk, ProjectId};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::{tempdir, TempDir};

fn make_persistent_store() -> (PersistentStore, TempDir) {
    let dir = tempdir().unwrap();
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

fn expire_chunk(store: &PersistentStore, tenant: &TenantId, chunk_id: &ChunkId) {
    store
        .metadata()
        .update_lifecycle(
            tenant,
            chunk_id,
            &LifecycleDelta {
                status: Some(ChunkStatus::Expired),
                lifecycle_updated_at_ms: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
}

fn default_purge_options(
    tenant: &TenantId,
    project_id: Option<&str>,
    apply: bool,
    archive: Option<PathBuf>,
) -> purge::PurgeOptions {
    purge::PurgeOptions {
        tenant_id: tenant.to_string(),
        project_id: project_id.map(str::to_string),
        older_than_days: 1,
        limit: 100,
        include_unreadable_active: false,
        archive,
        apply,
        vacuum_metadata: false,
        rewrite_segments: false,
    }
}

fn segment_payloads_contain(root: &std::path::Path, tenant: &TenantId, needle: &str) -> bool {
    let segments_dir = root.join("tenants").join(tenant.as_str()).join("segments");
    let Ok(entries) = std::fs::read_dir(segments_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let payload = entry.path().join("payload.bin");
        std::fs::read(payload)
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).contains(needle))
            .unwrap_or(false)
    })
}

fn write_tenant_scope(project_dir: &std::path::Path, body: &str) {
    std::fs::create_dir_all(project_dir.join(".memd")).unwrap();
    std::fs::write(project_dir.join(".memd/tenant_scope.json"), body).unwrap();
}

#[test]
fn parse_chunk_types() {
    assert!(matches!(parse_chunk_type("code"), Ok(ChunkType::Code)));
    assert!(matches!(parse_chunk_type("DOC"), Ok(ChunkType::Doc)));
    assert!(matches!(parse_chunk_type("Trace"), Ok(ChunkType::Trace)));
    assert!(parse_chunk_type("invalid").is_err());
}

#[tokio::test]
async fn cli_add_validation_splitting_and_usage_on_failure() {
    // 1. Failed CLI add must not record usage events.
    let (pstore, dir) = make_persistent_store();
    let conn = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_cli_add BEFORE INSERT ON chunks
        BEGIN SELECT RAISE(ABORT, 'injected CLI add failure'); END;",
    )
    .unwrap();
    let err = cli_add_rendered(
        &pstore,
        None,
        CliAddRenderOptions {
            tenant_id: "cli_usage_ops".into(),
            text: "A durable note whose storage will fail".into(),
            chunk_type: ChunkType::Doc,
            project_id: None,
            tags: None,
            source_uri: None,
            source_path: None,
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("injected CLI add failure"));
    assert!(pstore
        .metadata()
        .usage_events_since(0, Some("cli_usage_ops"), None)
        .unwrap()
        .is_empty());

    // 2. Low-signal progress note is rejected by quality gate.
    let store = MemoryStore::new();
    let err = run_cli(
        &store,
        None,
        CliCommand::Add {
            tenant_id: Some("quality_gate_cli".to_string()),
            text: "starting to inspect the files".to_string(),
            chunk_type: ChunkType::Summary,
            project_id: None,
            tags: Some(vec!["kind:progress".to_string()]),
            source_uri: None,
            source_path: None,
            warm: WarmMode::Off,
        },
    )
    .await
    .expect_err("CLI add should reject low-signal progress");
    assert!(err
        .to_string()
        .contains("memory.add rejected by quality gate"));

    // 3. Long document split returns every stored chunk id, starting with chunk_id.
    let rendered = cli_add_rendered(
        &store,
        None,
        CliAddRenderOptions {
            tenant_id: "cli_split_ids".to_string(),
            text: "A deterministic sentence for split identity verification. ".repeat(80),
            chunk_type: ChunkType::Doc,
            project_id: Some("identity-contract".to_string()),
            tags: None,
            source_uri: None,
            source_path: None,
        },
    )
    .await
    .unwrap();
    let response: Value = serde_json::from_str(&rendered).unwrap();
    let stored_ids = response["stored_chunk_ids"].as_array().unwrap();
    assert!(stored_ids.len() > 1);
    assert_eq!(stored_ids[0], response["chunk_id"]);
}

#[tokio::test]
async fn export_writes_markdown_and_json_outputs() {
    let dir = tempdir().unwrap();

    // Markdown export
    let md_store = MemoryStore::new();
    let md_tenant = TenantId::new("export_tenant").unwrap();
    md_store
        .add(
            MemoryChunk::new(md_tenant, "export me", ChunkType::Doc)
                .with_tags(vec!["ctx:doc".to_string(), "quality".to_string()])
                .with_project(ProjectId::from("demo_project")),
        )
        .await
        .unwrap();
    let md_path = dir.path().join("export.md");
    run_cli(
        &md_store,
        None,
        CliCommand::Export {
            tenant_id: Some("export_tenant".to_string()),
            format: ExportFormat::Markdown,
            output: Some(md_path.clone()),
            page_size: 100,
        },
    )
    .await
    .unwrap();
    let md_content = std::fs::read_to_string(&md_path).unwrap();
    assert!(md_content.contains("# memd export"));
    assert!(md_content.contains("export me"));
    assert!(md_content.contains("demo_project"));

    // JSON export
    let json_store = MemoryStore::new();
    let json_tenant = TenantId::new("export_json_tenant").unwrap();
    json_store
        .add(MemoryChunk::new(
            json_tenant,
            "json export chunk",
            ChunkType::Decision,
        ))
        .await
        .unwrap();
    let json_path = dir.path().join("export.json");
    run_cli(
        &json_store,
        None,
        CliCommand::Export {
            tenant_id: Some("export_json_tenant".to_string()),
            format: ExportFormat::Json,
            output: Some(json_path.clone()),
            page_size: 100,
        },
    )
    .await
    .unwrap();
    let parsed: Value =
        serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    let rows = parsed.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["text"], "json export chunk");
}

#[tokio::test]
async fn agent_context_builds_cli_prefetch_payload() {
    let (store, data_dir) = make_persistent_store();
    let tenant = TenantId::new("agent_context_tenant").unwrap();
    let chunk = MemoryChunk::new(
        tenant,
        "experience_id=mt-schema-defaults-v1 repair rule: shared defaults belong in one schema layer",
        ChunkType::Research,
    )
    .with_project(ProjectId::from("schema_defaults"));
    store.add(chunk).await.unwrap();

    let payload = cli_agent_context_payload(
        &store,
        "agent_context_tenant",
        Some("schema_defaults"),
        Some("task-schema-defaults"),
        Some("thread-schema-defaults"),
        &[
            "mt-schema-defaults-v1 repair rules".to_string(),
            "private-agent-context-query-7a19".to_string(),
        ],
        5,
        1200,
        CliQueryMode::Generic,
        false,
        false,
    )
    .await
    .unwrap();

    assert_eq!(payload["interface"], "cli_prefetch");
    assert!(payload["retrieval_episode_id"].as_str().is_some());
    assert!(payload["result_count"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(payload["ranking_policy"]["mode"], "off");
    let markdown = render_agent_context(&payload, ExportFormat::Markdown).unwrap();
    assert!(markdown.contains("mt-schema-defaults-v1"));
    assert!(markdown.contains("interface: `cli_only`"));

    let dir = tempdir().unwrap();
    write_cli_log(Some(dir.path()), "memd_search", &payload).unwrap();
    let files = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    assert!(files.iter().any(|name| name.starts_with("memd_search_")));
    assert!(files.iter().any(|name| name == "memd_search_log.jsonl"));

    for name in ["metadata.db", "metadata.db-wal"] {
        let path = data_dir.path().join(name);
        if path.exists() {
            let bytes = std::fs::read(path).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("private-agent-context-query-7a19"));
        }
    }
}

#[tokio::test]
async fn memory_md_scoping_global_limit_and_explain_report() {
    let store = MemoryStore::new();
    let tenant = TenantId::new("memory_md_tenant").unwrap();
    store
        .add(
            MemoryChunk::new(
                tenant.clone(),
                "Project architecture configuration deployment key decisions tradeoffs: \
                 Decision: use project-scoped metadata before payload reads.",
                ChunkType::Decision,
            )
            .with_project(ProjectId::from("memory_md_project"))
            .with_tags(vec!["kind:decision".to_string(), "priority:9".to_string()]),
        )
        .await
        .unwrap();
    store
        .add(
            MemoryChunk::new(
                tenant,
                "Machine wide reusable takeaways best practices recurring issues important paths \
                 how to solve: stop stale warm workers before replacing the bundled binary. \
                 Agent action: Check for stale warm workers before replacing a bundled binary.",
                ChunkType::Summary,
            )
            .with_tags(vec!["kind:finish".to_string(), "priority:7".to_string()]),
        )
        .await
        .unwrap();

    // With global_limit > 0: includes both project and machine-wide libraries.
    let dir = tempdir().unwrap();
    run_cli(
        &store,
        None,
        CliCommand::MemoryMd {
            tenant_id: Some("memory_md_tenant".to_string()),
            project_id: Some("memory_md_project".to_string()),
            project_dir: dir.path().to_path_buf(),
            output: PathBuf::from("memory_full.md"),
            project_limit: 10,
            global_limit: 10,
            lesson_limit: 3,
            candidate_k: 10,
            explain_output: None,
        },
    )
    .await
    .unwrap();
    let full = std::fs::read_to_string(dir.path().join("memory_full.md")).unwrap();
    assert!(full.contains("## Project Fact Library"));
    assert!(full.contains("use project-scoped metadata before payload reads"));
    assert!(full.contains("memory_md_project"));
    assert!(full.contains("## Machine-Wide Fact Library"));
    assert!(full.contains("stop stale warm workers before replacing the bundled binary"));
    assert!(full.contains("priority:"));

    // With global_limit == 0 and explain_output: omits global section and emits audit report.
    run_cli(
        &store,
        None,
        CliCommand::MemoryMd {
            tenant_id: Some("memory_md_tenant".to_string()),
            project_id: Some("memory_md_project".to_string()),
            project_dir: dir.path().to_path_buf(),
            output: PathBuf::from("memory_scoped.md"),
            project_limit: 10,
            global_limit: 0,
            lesson_limit: 3,
            candidate_k: 10,
            explain_output: Some(PathBuf::from("memory-explain.json")),
        },
    )
    .await
    .unwrap();
    let scoped = std::fs::read_to_string(dir.path().join("memory_scoped.md")).unwrap();
    assert!(scoped.contains("## Project Fact Library"));
    assert!(scoped.contains("use project-scoped metadata before payload reads"));
    assert!(!scoped.contains("## Machine-Wide Fact Library"));
    assert!(!scoped.contains("stop stale warm workers before replacing the bundled binary"));

    let report: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("memory-explain.json")).unwrap(),
    )
    .unwrap();
    let displayed = report["project"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["display_status"] == "displayed")
        .expect("expected at least one displayed candidate explanation");
    assert_eq!(displayed["display_rank"], 1);
    assert_eq!(displayed["filter_reason"], Value::Null);
    assert!(displayed["priority_breakdown"]["total"].as_f64().unwrap() > 0.0);
    assert_eq!(displayed["source"], "scan");
    assert_eq!(displayed["mode"], "scan");
    assert_eq!(displayed["query"], "");
}

#[tokio::test]
async fn eval_memory_md_actionable_and_gold_file_fixtures() {
    // 1. Actionable fixture without gold file.
    let store = MemoryStore::new();
    let tenant = TenantId::new("memory_md_eval_tenant").unwrap();
    let project = ProjectId::from("memory_md_eval_project");
    for (text, tags, chunk_type) in [
        (
            "Project architecture configuration deployment key decisions tradeoffs: \
             Decision: keep project scopes explicit. Rationale: aliases hide drift.",
            vec!["kind:decision".to_string(), "priority:9".to_string()],
            ChunkType::Decision,
        ),
        (
            "Project recurring failures bugs timeouts blockers fixes how to solve: \
             Validation: cargo test -p memd passed after the memory-md evaluator.",
            vec!["kind:finish".to_string(), "priority:8".to_string()],
            ChunkType::Summary,
        ),
        (
            "Project recurring failures bugs timeouts blockers fixes how to solve: \
             Root cause: generated wrappers used to occupy startup memory.",
            vec!["kind:finish".to_string(), "priority:8".to_string()],
            ChunkType::Summary,
        ),
        (
            "Project takeaways best practices key decisions recurring issues important files paths \
             how to solve: Command: memd eval-memory-md --tenant-id t --project-id p.",
            vec!["kind:run".to_string(), "priority:8".to_string()],
            ChunkType::Trace,
        ),
        (
            "Project takeaways best practices key decisions recurring issues important files paths \
             how to solve: Follow-up: keep the useful-top-10 threshold at 0.8.",
            vec!["kind:finish".to_string(), "priority:8".to_string()],
            ChunkType::Summary,
        ),
    ] {
        store
            .add(
                MemoryChunk::new(tenant.clone(), text.to_string(), chunk_type)
                    .with_project(project.clone())
                    .with_tags(tags),
            )
            .await
            .unwrap();
    }

    let dir = tempdir().unwrap();
    run_cli(
        &store,
        None,
        CliCommand::EvalMemoryMd {
            tenant_id: Some("memory_md_eval_tenant".to_string()),
            project_id: Some("memory_md_eval_project".to_string()),
            project_dir: dir.path().to_path_buf(),
            output: PathBuf::from("memory-eval.md"),
            project_limit: 10,
            candidate_k: 20,
            top_n: 10,
            min_useful_ratio: 0.8,
            max_generated_wrappers: 0,
            gold_file: None,
        },
    )
    .await
    .unwrap();

    // 2. Synthetic gold file passes and does not overwrite existing memory.md.
    let gold_store = MemoryStore::new();
    let gold_tenant = TenantId::new("memory_md_gold_eval_tenant").unwrap();
    let gold_project = ProjectId::from("memory_md_gold_eval_project");
    gold_store
        .add(
            MemoryChunk::new(
                gold_tenant,
                "Project architecture configuration deployment key decisions tradeoffs: \
                 Validation: gold-file startup fixture has concrete work. \
                 Agent action: Verify the gold-file project before accepting startup context.",
                ChunkType::Summary,
            )
            .with_project(gold_project)
            .with_tags(vec!["kind:finish".to_string(), "priority:9".to_string()]),
        )
        .await
        .unwrap();

    let gold_dir = tempdir().unwrap();
    std::fs::create_dir_all(gold_dir.path().join("tasks")).unwrap();
    std::fs::write(
        gold_dir.path().join("tasks/todo.md"),
        "# Gold Work\n\n- [ ] verify gold fixture\n",
    )
    .unwrap();
    let gold_path = gold_dir.path().join("gold.json");
    let memory_path = gold_dir.path().join("memory.md");
    std::fs::write(&memory_path, "existing project memory\n").unwrap();
    std::fs::write(
        &gold_path,
        format!(
            r#"{{
  "projects": [
    {{
      "name": "gold",
      "project_dir": "{}",
      "must_contain": ["Project Fact Library"],
      "must_not_contain": ["Latest Project State"],
      "max_fragments": 0,
      "max_unrelated_machine_items": 1
    }}
  ]
}}"#,
            gold_dir.path().display()
        ),
    )
    .unwrap();

    run_cli(
        &gold_store,
        None,
        CliCommand::EvalMemoryMd {
            tenant_id: Some("memory_md_gold_eval_tenant".to_string()),
            project_id: Some("memory_md_gold_eval_project".to_string()),
            project_dir: gold_dir.path().to_path_buf(),
            output: PathBuf::from("memory-eval.md"),
            project_limit: 10,
            candidate_k: 20,
            top_n: 10,
            min_useful_ratio: 0.8,
            max_generated_wrappers: 0,
            gold_file: Some(gold_path),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(memory_path).unwrap(),
        "existing project memory\n"
    );
}

#[tokio::test]
async fn eval_retrieval_pass_and_precision_failure() {
    let store = MemoryStore::new();
    let tenant = TenantId::new("retrieval_eval_tenant").unwrap();
    let project = ProjectId::from("retrieval_eval_project");
    let useful_a = store
        .add(
            MemoryChunk::new(
                tenant.clone(),
                "alpha retrieval gate exactneedle decision: keep fixed useful chunk ids.",
                ChunkType::Decision,
            )
            .with_project(project.clone())
            .with_tags(vec!["kind:decision".to_string(), "priority:9".to_string()]),
        )
        .await
        .unwrap();
    let useful_b = store
        .add(
            MemoryChunk::new(
                tenant,
                "alpha retrieval gate exactneedle validation: precision at k is measured.",
                ChunkType::Summary,
            )
            .with_project(project)
            .with_tags(vec!["kind:finish".to_string(), "priority:8".to_string()]),
        )
        .await
        .unwrap();

    let dir = tempdir().unwrap();
    let queries = dir.path().join("retrieval_queries.jsonl");
    std::fs::write(
        &queries,
        format!(
            "{}\n",
            json!({
                "label": "alpha_gate",
                "query": "alpha retrieval gate exactneedle",
                "useful_chunk_ids": [useful_a.to_string(), useful_b.to_string()],
            })
        ),
    )
    .unwrap();

    // Passes when precision@3 >= 0.6 (2 useful chunks out of 3).
    run_cli(
        &store,
        None,
        CliCommand::EvalRetrieval {
            tenant_id: "retrieval_eval_tenant".to_string(),
            project_id: Some("retrieval_eval_project".to_string()),
            project_dir: dir.path().to_path_buf(),
            queries: Some(queries.clone()),
            k: 3,
            min_precision_at_k: 0.6,
            min_hit_rate_at_k: 1.0,
            min_known_recall_at_k: 0.0,
            min_mrr: 0.0,
        },
    )
    .await
    .unwrap();

    // Fails when requiring precision@5 == 1.0 with only 2 useful chunks.
    let err = run_cli(
        &store,
        None,
        CliCommand::EvalRetrieval {
            tenant_id: "retrieval_eval_tenant".to_string(),
            project_id: Some("retrieval_eval_project".to_string()),
            project_dir: dir.path().to_path_buf(),
            queries: Some(queries),
            k: 5,
            min_precision_at_k: 1.0,
            min_hit_rate_at_k: 1.0,
            min_known_recall_at_k: 0.0,
            min_mrr: 0.0,
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("max_possible_precision_at_5"), "{err}");
}

#[tokio::test]
async fn generic_search_suppresses_generated_digest_wrappers() {
    let store = MemoryStore::new();
    let tenant = TenantId::new("search_digest_suppression_tenant").unwrap();
    let project = ProjectId::from("search_digest_suppression_project");
    let generated = store
        .add(
            MemoryChunk::new(
                tenant.clone(),
                "gamma exactneedle generated wrapper should not surface in generic search",
                ChunkType::Summary,
            )
            .with_project(project.clone())
            .with_tags(vec![
                "task:status:generated".to_string(),
                "task:role:highlight_library".to_string(),
                "priority:9".to_string(),
            ]),
        )
        .await
        .unwrap();
    let useful = store
        .add(
            MemoryChunk::new(
                tenant,
                "gamma exactneedle durable decision should surface in generic search",
                ChunkType::Decision,
            )
            .with_project(project)
            .with_tags(vec!["kind:decision".to_string(), "priority:8".to_string()]),
        )
        .await
        .unwrap();

    let payload = search::cli_search_payload_silent(
        &store,
        "search_digest_suppression_tenant".to_string(),
        Some("search_digest_suppression_project".to_string()),
        "gamma exactneedle".to_string(),
        5,
        true,
        Some(4000),
        CliQueryMode::Generic,
        false,
        false,
        false,
    )
    .await
    .unwrap();
    let ids = payload["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["chunk_id"].as_str())
        .collect::<Vec<_>>();
    let generated = generated.to_string();
    let useful = useful.to_string();
    assert!(!ids.contains(&generated.as_str()), "{ids:?}");
    assert!(ids.contains(&useful.as_str()), "{ids:?}");
}

#[tokio::test]
async fn purge_lifecycle_dry_run_archive_guard_and_apply() {
    let (store, dir) = make_persistent_store();
    let tenant = TenantId::new("purge_lifecycle_tenant").unwrap();
    let project = ProjectId::from("purge_project");
    let hidden = store
        .add(
            MemoryChunk::new(
                tenant.clone(),
                "expired chunk payload must be archived before purge",
                ChunkType::Summary,
            )
            .with_project(project.clone()),
        )
        .await
        .unwrap();
    let durable = store
        .add(
            MemoryChunk::new(
                tenant.clone(),
                "durable decision must remain searchable after purge",
                ChunkType::Decision,
            )
            .with_project(project),
        )
        .await
        .unwrap();
    expire_chunk(&store, &tenant, &hidden);

    // 1. Dry-run reports candidates without mutating.
    let dry = purge::run_purge(
        &store,
        default_purge_options(&tenant, Some("purge_project"), false, None),
    )
    .await
    .unwrap();
    assert_eq!(dry["status"], "dry_run");
    assert_eq!(dry["candidate_count"], 1);
    assert!(store.get(&tenant, &hidden).await.unwrap().is_some());
    assert!(store.get(&tenant, &durable).await.unwrap().is_some());

    // 2. Apply without --archive fails closed without deleting.
    let err = purge::run_purge(
        &store,
        default_purge_options(&tenant, Some("purge_project"), true, None),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("requires --archive"),
        "unexpected error: {err}"
    );
    assert!(store.get(&tenant, &hidden).await.unwrap().is_some());

    // 3. Apply with archive + vacuum removes hidden metadata and verifies archive.
    let archive = dir.path().join("purge-archive.json");
    let mut opts =
        default_purge_options(&tenant, Some("purge_project"), true, Some(archive.clone()));
    opts.vacuum_metadata = true;
    let report = purge::run_purge(&store, opts).await.unwrap();

    assert_eq!(report["status"], "completed");
    assert_eq!(report["candidate_count"], 1);
    assert_eq!(report["hard_deleted_metadata_rows"], 1);
    assert_eq!(report["archive_verification"]["status"], "verified");
    assert_eq!(
        report["archive_verification"]["tenant_id"].as_str(),
        Some(tenant.as_str())
    );
    assert_eq!(
        report["archive_verification"]["project_id"].as_str(),
        Some("purge_project")
    );
    assert_eq!(report["archive_verification"]["record_count"], 1);
    assert_eq!(report["archive_verification"]["payload_available_count"], 1);
    let archive_text = std::fs::read_to_string(&archive).unwrap();
    assert!(archive_text.contains("memd_purge_archive_v1"));
    assert!(archive_text.contains("expired chunk payload must be archived before purge"));
    assert!(store.get(&tenant, &hidden).await.unwrap().is_none());
    assert!(store.get(&tenant, &durable).await.unwrap().is_some());
    let rows = store
        .metadata()
        .list_recent_for_project(&tenant, Some("purge_project"), 10)
        .unwrap();
    assert!(!rows.iter().any(|row| row.chunk_id == hidden));
    assert!(rows.iter().any(|row| row.chunk_id == durable));
}

#[tokio::test]
async fn purge_unreadable_active_dry_run_and_apply() {
    let (store, dir) = make_persistent_store();
    let tenant = TenantId::new("purge_unreadable_tenant").unwrap();
    let project = ProjectId::from("purge_project");
    let unreadable_text = "unreadable live payload should be represented by metadata archive";
    let unreadable = store
        .add(
            MemoryChunk::new(tenant.clone(), unreadable_text, ChunkType::Summary)
                .with_project(project.clone()),
        )
        .await
        .unwrap();
    let healthy = store
        .add(
            MemoryChunk::new(
                tenant.clone(),
                "healthy live payload must survive unreadable purge",
                ChunkType::Decision,
            )
            .with_project(project),
        )
        .await
        .unwrap();
    let meta = store
        .metadata()
        .get(&tenant, &unreadable)
        .unwrap()
        .expect("unreadable metadata");
    let conn = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
    conn.execute(
        "UPDATE chunks SET segment_id = ?1 WHERE tenant_id = ?2 AND chunk_id = ?3",
        rusqlite::params![
            (meta.segment_id + 10_000) as i64,
            tenant.as_str(),
            unreadable.to_string()
        ],
    )
    .unwrap();
    drop(conn);

    // Excluded by default in dry-run.
    let default_report = purge::run_purge(
        &store,
        default_purge_options(&tenant, Some("purge_project"), false, None),
    )
    .await
    .unwrap();
    assert_eq!(default_report["candidate_count"], 0);

    // Included when include_unreadable_active = true.
    let mut dry_opts = default_purge_options(&tenant, Some("purge_project"), false, None);
    dry_opts.include_unreadable_active = true;
    let dry = purge::run_purge(&store, dry_opts).await.unwrap();
    assert_eq!(dry["status"], "dry_run");
    assert_eq!(dry["candidate_count"], 1);
    assert_eq!(dry["hidden_candidate_count"], 0);
    assert_eq!(dry["unreadable_active_candidate_count"], 1);
    assert_eq!(dry["include_unreadable_active"], true);
    assert!(dry["candidate_ids"]
        .as_array()
        .unwrap()
        .iter()
        .any(|id| id.as_str() == Some(&unreadable.to_string())));
    assert!(store.get(&tenant, &healthy).await.unwrap().is_some());

    // Apply archives metadata with payload_available = false and deletes row.
    let archive = dir.path().join("purge-unreadable-archive.json");
    let mut apply_opts =
        default_purge_options(&tenant, Some("purge_project"), true, Some(archive.clone()));
    apply_opts.include_unreadable_active = true;
    let report = purge::run_purge(&store, apply_opts).await.unwrap();

    assert_eq!(report["status"], "completed");
    assert_eq!(report["candidate_count"], 1);
    assert_eq!(report["unreadable_active_candidate_count"], 1);
    assert_eq!(report["soft_deleted_before_purge"], 1);
    assert_eq!(report["hard_deleted_metadata_rows"], 1);
    assert_eq!(report["archive_verification"]["status"], "verified");
    assert_eq!(report["archive_verification"]["record_count"], 1);
    assert_eq!(report["archive_verification"]["payload_missing_count"], 1);
    assert!(report["archive_verification"]["archive_sha256"]
        .as_str()
        .is_some_and(|hash| hash.len() == 64));
    assert!(store
        .metadata()
        .get(&tenant, &unreadable)
        .unwrap()
        .is_none());
    assert!(store.get(&tenant, &healthy).await.unwrap().is_some());

    let archive_text = std::fs::read_to_string(&archive).unwrap();
    assert!(archive_text.contains("memd_purge_archive_v1"));
    assert!(archive_text.contains("unreadable_active_payload"));
    assert!(archive_text.contains("\"payload_available\": false"));
    assert!(archive_text.contains(unreadable_text));
}

#[tokio::test]
async fn purge_apply_rebuilds_hnsw_for_hidden_dense_entries() {
    use crate::embeddings::{Embedder, MockEmbedder};
    use crate::store::dense::{DenseSearchConfig, DenseSearcher};

    let dir = tempdir().unwrap();
    let mut store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        segment_max_chunks: 100,
        wal_checkpoint_interval: 10,
        enable_dense_search: false,
        enable_hybrid_search: false,
        enable_async_indexing: false,
        ..Default::default()
    })
    .unwrap();
    let embedder = Arc::new(MockEmbedder::new());
    let dense = Arc::new(DenseSearcher::with_embedder(
        Arc::clone(&embedder) as Arc<dyn Embedder>,
        DenseSearchConfig {
            persist: false,
            ..Default::default()
        },
    ));
    store.set_dense_searcher_for_tests(Arc::clone(&dense));

    let tenant = TenantId::new("purge_hnsw_rebuild_tenant").unwrap();
    let project = ProjectId::from("purge_project");
    let hidden = store
        .add(
            MemoryChunk::new(
                tenant.clone(),
                "expired dense hnsw payload must be excluded during purge rebuild",
                ChunkType::Summary,
            )
            .with_project(project.clone()),
        )
        .await
        .unwrap();
    let durable = store
        .add(
            MemoryChunk::new(
                tenant.clone(),
                "durable dense hnsw payload must remain searchable after purge rebuild",
                ChunkType::Decision,
            )
            .with_project(project),
        )
        .await
        .unwrap();
    expire_chunk(&store, &tenant, &hidden);

    let hidden_set = HashSet::from([hidden.clone()]);
    let durable_set = HashSet::from([durable.clone()]);
    assert!(dense.has_valid_embeddings_for_chunks(&tenant, &hidden_set));
    assert!(dense.has_valid_embeddings_for_chunks(&tenant, &durable_set));

    let archive = dir.path().join("purge-hnsw-archive.json");
    let report = purge::run_purge(
        &store,
        default_purge_options(&tenant, Some("purge_project"), true, Some(archive)),
    )
    .await
    .unwrap();

    assert_eq!(report["status"], "completed");
    assert_eq!(report["candidate_count"], 1);
    assert_eq!(report["compaction"]["hnsw_rebuilt"], true);
    assert_eq!(
        report["compaction"]["hnsw_rebuild"]["embeddings_excluded"],
        1
    );
    assert!(!dense.has_valid_embeddings_for_chunks(&tenant, &hidden_set));
    assert!(dense.has_valid_embeddings_for_chunks(&tenant, &durable_set));
    assert!(store.get(&tenant, &hidden).await.unwrap().is_none());
    assert!(store.get(&tenant, &durable).await.unwrap().is_some());

    let dense_results = dense
        .search(&tenant, "durable dense hnsw payload", 10)
        .await
        .unwrap();
    assert!(dense_results
        .iter()
        .any(|result| result.chunk_id == durable));
    assert!(!dense_results.iter().any(|result| result.chunk_id == hidden));
}

#[tokio::test]
async fn purge_apply_rewrites_segments_to_reclaim_hidden_payload_bytes() {
    let (store, dir) = make_persistent_store();
    let tenant = TenantId::new("purge_segment_rewrite_tenant").unwrap();
    let project = ProjectId::from("purge_project");
    let hidden_text = format!(
        "expired segment rewrite payload unique_hidden_marker {}",
        "x".repeat(900)
    );
    let durable_text = "durable segment rewrite payload unique_durable_marker";
    let hidden = store
        .add(
            MemoryChunk::new(tenant.clone(), hidden_text, ChunkType::Summary)
                .with_project(project.clone()),
        )
        .await
        .unwrap();
    let durable = store
        .add(
            MemoryChunk::new(tenant.clone(), durable_text, ChunkType::Decision)
                .with_project(project),
        )
        .await
        .unwrap();
    expire_chunk(&store, &tenant, &hidden);

    let archive = dir.path().join("purge-segment-rewrite-archive.json");
    let mut opts = default_purge_options(&tenant, Some("purge_project"), true, Some(archive));
    opts.rewrite_segments = true;
    let report = purge::run_purge(&store, opts).await.unwrap();

    assert_eq!(report["status"], "completed");
    assert_eq!(report["hard_deleted_metadata_rows"], 1);
    assert_eq!(report["segment_rewrite"]["segments_rewritten"], 1);
    assert_eq!(report["segment_rewrite"]["chunks_moved"], 1);
    assert!(
        report["segment_rewrite"]["bytes_reclaimed"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(store.get(&tenant, &hidden).await.unwrap().is_none());
    assert!(store.get(&tenant, &durable).await.unwrap().is_some());
    assert!(!segment_payloads_contain(
        dir.path(),
        &tenant,
        "unique_hidden_marker"
    ));
    assert!(segment_payloads_contain(
        dir.path(),
        &tenant,
        "unique_durable_marker"
    ));
}

#[tokio::test]
async fn call_and_batch_jsonl_execute_local_operations() {
    let store = MemoryStore::new();

    // Direct CLI tool call parity (memory.add -> memory.get -> task.start).
    let add_value = cli_call_tool(
        &store,
        None,
        "memory.add",
        json!({
            "tenant_id": "call_tenant",
            "project_id": "call_project",
            "type": "doc",
            "text": "call parity marker: local executable operation",
            "tags": ["kind:parity"]
        }),
    )
    .await
    .unwrap();
    let chunk_id = unwrap_content_payload(add_value).unwrap()["chunk_id"]
        .as_str()
        .unwrap()
        .to_string();

    let get_value = cli_call_tool(
        &store,
        None,
        "memory.get",
        json!({
            "tenant_id": "call_tenant",
            "chunk_id": chunk_id
        }),
    )
    .await
    .unwrap();
    assert!(unwrap_content_payload(get_value).unwrap()["chunk"]["text"]
        .as_str()
        .is_some_and(|text| text.contains("local executable operation")));

    let task_value = cli_call_tool(
        &store,
        None,
        "task.start",
        json!({
            "tenant_id": "call_tenant",
            "project_id": "call_project",
            "goal": "prove CLI call parity"
        }),
    )
    .await
    .unwrap();
    assert!(unwrap_content_payload(task_value).unwrap()["task_id"]
        .as_str()
        .is_some());

    // Batch JSONL runs multiple calls through one store.
    let input = r#"
{"tool":"memory.add","arguments":{"tenant_id":"batch_tenant","project_id":"batch_project","type":"doc","text":"batch marker one"}}
{"tool":"memory.stats","arguments":{"tenant_id":"batch_tenant"}}
"#;
    let rendered = run_batch_jsonl(&store, None, input, false).await.unwrap();
    let rows = rendered
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["ok"], true);
    assert_eq!(rows[1]["ok"], true);
    assert_eq!(rows[1]["tool"], "memory.stats");
    assert!(rows[1]["result"]["total_chunks"].as_u64().unwrap_or(0) >= 1);
}

#[test]
fn warm_socket_path_stability_and_long_dir_fallback() {
    use sha2::{Digest, Sha256};

    let dir = tempdir().unwrap();
    let config = WarmProcessConfig {
        data_dir: dir.path().join("data"),
        config_path: None,
        embedding_model: "all-minilm".to_string(),
        search_variant: "hybrid-feature".to_string(),
    };

    let same = warm_socket_path(&config);
    assert_eq!(same, warm_socket_path(&config));
    assert!(same.ends_with("memd.sock"));

    // Pure function of data_dir only (not version, protocol, model, or variant).
    let mut hasher = Sha256::new();
    hasher.update(config.data_dir.display().to_string().as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    assert_eq!(
        same,
        config
            .data_dir
            .join("warm")
            .join(&hex[..16])
            .join("memd.sock")
    );

    let mut dense = config.clone();
    dense.search_variant = "dense-only".to_string();
    assert_eq!(same, warm_socket_path(&dense));

    let mut other = config.clone();
    other.data_dir = dir.path().join("other-data");
    assert_ne!(same, warm_socket_path(&other));

    // Long data_dir falls back to short runtime/temp path (<100 chars).
    let long_config = WarmProcessConfig {
        data_dir: PathBuf::from("/tmp").join("a".repeat(180)),
        config_path: None,
        embedding_model: "all-minilm".to_string(),
        search_variant: "hybrid-feature".to_string(),
    };
    let socket = warm_socket_path(&long_config);
    assert!(socket.to_string_lossy().len() < 100);
    #[cfg(unix)]
    let fallback_name = format!("memd-warm-{}", unsafe { libc::geteuid() });
    #[cfg(not(unix))]
    let fallback_name = "memd-warm";
    let expected_root = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|runtime| PathBuf::from(runtime).join("memd-warm"))
        .unwrap_or_else(|| std::env::temp_dir().join(fallback_name));
    assert!(socket.starts_with(expected_root));
}

#[tokio::test]
async fn init_guardrails_idempotent_upsert_and_scope_files() {
    let store = MemoryStore::new();
    let dir = tempdir().unwrap();
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    run_cli(
        &store,
        None,
        CliCommand::Init {
            tenant_id: "demo_tenant".to_string(),
            project_dir: project_dir.clone(),
            project_id: Some("demo_project".to_string()),
            memd_command: "memd".to_string(),
            memd_data_dir: Some(PathBuf::from("/tmp/memd-data")),
            write_agent_files: true,
        },
    )
    .await
    .unwrap();

    let guardrails =
        std::fs::read_to_string(project_dir.join(".memd/memory_guardrails.md")).unwrap();
    for needle in [
        "demo_tenant",
        "memory-md",
        "memory.md",
        "memd agent-context",
        "memd add",
        ".memd/project_scope.json",
    ] {
        assert!(guardrails.contains(needle), "missing {needle}");
    }
    assert!(!project_dir.join(".memd/mcp_config_claude.json").exists());
    assert!(!project_dir.join(".memd/mcp_config_codex.toml").exists());

    let tenant_scope: Value = serde_json::from_str(
        &std::fs::read_to_string(project_dir.join(".memd/tenant_scope.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(tenant_scope["write_tenant"], "demo_tenant");
    assert_eq!(tenant_scope["data_dir"], "/tmp/memd-data");
    assert!(tenant_scope.get("read_tenants").is_none());
    assert!(tenant_scope.get("scope").is_none());

    let project_scope: Value = serde_json::from_str(
        &std::fs::read_to_string(project_dir.join(".memd/project_scope.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(project_scope["tenant_id"], "demo_tenant");
    assert_eq!(project_scope["project_id"], "demo_project");
    assert!(project_scope.get("read_tenants").is_none());
    assert_eq!(project_scope["interface"], "cli");
    assert_eq!(project_scope["cli_command"], "memd");

    // Re-running init updates the existing guardrail block without duplicating markers.
    run_cli(
        &store,
        None,
        CliCommand::Init {
            tenant_id: "tenant_two".to_string(),
            project_dir: project_dir.clone(),
            project_id: Some("demo_project".to_string()),
            memd_command: "memd".to_string(),
            memd_data_dir: None,
            write_agent_files: true,
        },
    )
    .await
    .unwrap();
    let agents = std::fs::read_to_string(project_dir.join("AGENTS.md")).unwrap();
    assert_eq!(agents.matches("memd-guardrails:start").count(), 1);
    assert!(agents.contains("tenant_two"));

    // Persists data_dir even when write_agent_files is false.
    let local_dir = dir.path().join("local_only");
    std::fs::create_dir_all(&local_dir).unwrap();
    run_cli(
        &store,
        None,
        CliCommand::Init {
            tenant_id: "t_local".to_string(),
            project_dir: local_dir.clone(),
            project_id: Some("p".to_string()),
            memd_command: "memd".to_string(),
            memd_data_dir: Some(PathBuf::from("/tmp/memd-data-local")),
            write_agent_files: false,
        },
    )
    .await
    .unwrap();
    let local_scope: Value = serde_json::from_str(
        &std::fs::read_to_string(local_dir.join(".memd/tenant_scope.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(local_scope["data_dir"], "/tmp/memd-data-local");
}

#[test]
fn discover_project_data_dir_cases() {
    // Missing .memd dir -> None
    let empty = tempdir().unwrap();
    assert!(discover_project_data_dir_from(empty.path()).is_none());

    // Single-dir scope content cases (valid abs, missing field, malformed JSON, relative path).
    let cases: &[(&str, &str, Option<&str>)] = &[
        (
            "abs",
            r#"{"primary_tenant":"t","write_tenant":"t","scope":"local","read_tenants":["t"],"data_dir":"/abs/path/to/data"}"#,
            Some("/abs/path/to/data"),
        ),
        (
            "missing_field",
            r#"{"primary_tenant":"t","write_tenant":"t","scope":"local","read_tenants":["t"]}"#,
            None,
        ),
        ("malformed", "{not json", None),
        (
            "relative",
            r#"{"primary_tenant":"t","write_tenant":"t","scope":"local","read_tenants":["t"],"data_dir":"subdir/data"}"#,
            Some("REL:subdir/data"),
        ),
    ];
    for (label, body, expected) in cases {
        let dir = tempdir().unwrap();
        let project = dir.path().join("project");
        write_tenant_scope(&project, body);
        let got = discover_project_data_dir_from(&project);
        let want = expected.map(|val| match val.strip_prefix("REL:") {
            Some(rel) => project.join(rel),
            None => PathBuf::from(val),
        });
        assert_eq!(got, want, "case {label}");
    }

    // Ancestor walk finds nearest .memd/tenant_scope.json.
    let walk = tempdir().unwrap();
    let outer = walk.path().join("outer");
    let nested = outer.join("a/b/c");
    std::fs::create_dir_all(&nested).unwrap();
    write_tenant_scope(
        &outer,
        r#"{"primary_tenant":"t","write_tenant":"t","scope":"local","read_tenants":["t"],"data_dir":"/discovered"}"#,
    );
    assert_eq!(
        discover_project_data_dir_from(&nested),
        Some(PathBuf::from("/discovered"))
    );

    // Inner broken config stops the walk instead of inheriting outer's data_dir.
    let inner = outer.join("inner");
    write_tenant_scope(
        &inner,
        r#"{"primary_tenant":"t","write_tenant":"t","scope":"local","read_tenants":["t"]}"#,
    );
    assert!(
        discover_project_data_dir_from(&inner).is_none(),
        "inner broken config must stop walk and not return outer's data_dir"
    );
}

#[test]
fn resolve_data_dir_and_export_markdown_dirs() {
    // resolve_data_dir absolutizes relative explicit arg and keeps absolute unchanged.
    let rel = resolve_data_dir(Some(&PathBuf::from("rel/data"))).unwrap();
    assert!(
        rel.is_absolute(),
        "expected absolute, got {}",
        rel.display()
    );
    assert!(rel.ends_with("rel/data"), "got {}", rel.display());
    let abs = PathBuf::from("/already/abs/data");
    assert_eq!(resolve_data_dir(Some(&abs)).unwrap(), abs);

    let home_default = dirs::home_dir().unwrap().join(".memd").join("data");

    // Explicit --data-dir overrides both ambient discovery and home default.
    let explicit = PathBuf::from("/explicit/path");
    assert_eq!(
        resolve_export_markdown_data_dirs(Some(&explicit)).unwrap(),
        vec![explicit.clone()]
    );

    let with_project = tempdir().unwrap();
    write_tenant_scope(
        with_project.path(),
        r#"{"primary_tenant":"t","write_tenant":"t","scope":"local","read_tenants":["t"],"data_dir":"/discovered/data"}"#,
    );
    assert_eq!(
        resolve_export_markdown_data_dirs_from(Some(&explicit), Some(with_project.path())).unwrap(),
        vec![explicit]
    );

    // Without --data-dir, discovery AUGMENTS home default (never replaces it).
    let augmented =
        resolve_export_markdown_data_dirs_from(None, Some(with_project.path())).unwrap();
    assert!(
        augmented.contains(&PathBuf::from("/discovered/data")),
        "{augmented:?}"
    );
    assert!(augmented.contains(&home_default), "{augmented:?}");

    // Without --data-dir and without project scope, falls back to home default.
    let empty = tempdir().unwrap();
    assert_eq!(
        resolve_export_markdown_data_dirs_from(None, Some(empty.path())).unwrap(),
        vec![home_default]
    );
}

#[test]
fn reject_if_any_symlink_inside_outdir_cases() {
    // Regular files and nonexistent components under outdir pass.
    let dir = tempdir().unwrap();
    let outdir = dir.path().join("outdir");
    std::fs::create_dir_all(outdir.join("a/b")).unwrap();
    std::fs::write(outdir.join("a/b/c.md"), "content").unwrap();
    reject_if_any_symlink_inside_outdir(&outdir.join("a/b/c.md"), &outdir).unwrap();
    reject_if_any_symlink_inside_outdir(&outdir.join("never/existed/yet.md"), &outdir).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};

        // 1. Leaf symlink inside outdir is refused and victim is untouched.
        let victim = dir.path().join("victim.md");
        std::fs::write(&victim, "pre-existing victim content").unwrap();
        symlink(&victim, outdir.join("a/b/leaf.md")).unwrap();
        let err =
            reject_if_any_symlink_inside_outdir(&outdir.join("a/b/leaf.md"), &outdir).unwrap_err();
        assert!(matches!(err, crate::error::MemdError::ValidationError(_)));
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "pre-existing victim content"
        );

        // 2. Intermediate directory symlink inside outdir is refused.
        let victim_dir = dir.path().join("victim_dir");
        std::fs::create_dir_all(&victim_dir).unwrap();
        symlink(&victim_dir, outdir.join("sub")).unwrap();
        let mid_target = outdir.join("sub/x.md");
        let err = reject_if_any_symlink_inside_outdir(&mid_target, &outdir).unwrap_err();
        assert!(matches!(err, crate::error::MemdError::ValidationError(_)));
        assert!(!victim_dir.join("x.md").exists());

        // 3. Outdir itself may be a symlink; only symlinks planted below it are refused.
        let real_outdir = dir.path().join("real");
        std::fs::create_dir_all(&real_outdir).unwrap();
        let symlink_outdir = dir.path().join("linked");
        symlink(&real_outdir, &symlink_outdir).unwrap();
        reject_if_any_symlink_inside_outdir(&symlink_outdir.join("sub/x.md"), &symlink_outdir)
            .unwrap();

        // 4. PermissionDenied (EACCES) fails closed as ValidationError.
        let locked = outdir.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = reject_if_any_symlink_inside_outdir(&locked.join("inner/x.md"), &outdir);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let err = result.expect_err("must fail closed on EACCES");
        assert!(matches!(err, crate::error::MemdError::ValidationError(_)));
    }
}
