//! Consolidated consolidation integration, review CLI, event consolidation
//! contract, and dream maintenance contract tests.

mod common;

mod consolidate_integration {
    use memd::cli::{run_cli, CliCommand};
    use memd::ops::{handle_memory_search, SearchParams};
    use memd::store::Store;
    use memd::types::ChunkStatus;
    use memd::{ChunkId, ChunkType, MemoryChunk, ProjectId, TenantId};
    use serde_json::Value;
    use tempfile::tempdir;

    use crate::common::persistent_store;

    static CONSOLIDATOR_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct MockConsolidatorEnv;

    impl MockConsolidatorEnv {
        fn set(response: &str) -> Self {
            std::env::set_var("MEMD_CONSOLIDATOR", "mock");
            std::env::set_var("MEMD_CONSOLIDATOR_MOCK_RESPONSE", response);
            Self
        }
    }

    impl Drop for MockConsolidatorEnv {
        fn drop(&mut self) {
            std::env::remove_var("MEMD_CONSOLIDATOR");
            std::env::remove_var("MEMD_CONSOLIDATOR_MOCK_RESPONSE");
        }
    }

    fn hit_ids(response: &Value) -> Vec<String> {
        let text = response
            .get("content")
            .and_then(|c| c.get(0))
            .and_then(|i| i.get("text"))
            .and_then(Value::as_str)
            .expect("search response content[0].text");
        let parsed: Value = serde_json::from_str(text).expect("result text is JSON");
        parsed
            .get("results")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| r.get("chunk_id").and_then(Value::as_str).map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn consolidate_replaces_raw_chunks_and_excludes_superseded() {
        let _env_guard = CONSOLIDATOR_ENV_LOCK.lock().await;
        let dir = tempdir().unwrap();
        let store = persistent_store(&dir.path().join("store")).await;
        let tenant = TenantId::new("t").unwrap();
        let project = "p";

        let mut ids = Vec::new();
        for i in 0..12 {
            let id = store
                .add(
                    MemoryChunk::new(
                        tenant.clone(),
                        format!("Run {i} hit the cache bug; the fix uses tenant scoped keys."),
                        ChunkType::Summary,
                    )
                    .with_project(ProjectId::from(project))
                    .with_tags(vec![
                        "kind:finish".to_string(),
                        "ctx:subsystem:cache".to_string(),
                    ]),
                )
                .await
                .unwrap();
            ids.push(id.to_string());
        }

        let entries: Vec<Value> = (0..3)
            .map(|g| {
                let group: Vec<&String> = ids[g * 4..g * 4 + 4].iter().collect();
                serde_json::json!({
                    "text": format!(
                        "Consolidated lesson {g}: the durable fix uses tenant scoped keys."
                    ),
                    "agent_action": "Reuse tenant-scoped keys when repairing this cache failure.",
                    "evidence": group,
                    "confidence": 0.9,
                    "supersedes": group,
                    "kind": "consolidated",
                    "priority": 8,
                })
            })
            .collect();
        let response = serde_json::to_string(&entries).unwrap();

        {
            let _mock_env = MockConsolidatorEnv::set(&response);
            run_cli(
                store.as_ref(),
                None,
                CliCommand::Consolidate {
                    tenant_id: Some("t".to_string()),
                    project_id: Some(project.to_string()),
                    project_dir: dir.path().to_path_buf(),
                    max_region: 50,
                    dry_run: false,
                    background: false,
                    force: false,
                    promote: true,
                    legacy_immediate: false,
                    warm: memd::cli::WarmMode::Off,
                },
            )
            .await
            .expect("consolidate run");
        }

        let all = store
            .list_chunks_for_project(&tenant, Some(project), 500, 0)
            .await
            .unwrap();
        let consolidated: Vec<&MemoryChunk> = all
            .iter()
            .filter(|c| c.tags.iter().any(|t| t == "kind:consolidated"))
            .collect();
        assert_eq!(consolidated.len(), 3, "expected 3 consolidated chunks");
        for chunk in &consolidated {
            assert!(chunk.tags.iter().any(|t| t.starts_with("supersedes:")));
            assert!(chunk.tags.iter().any(|t| t == "consolidator:mock"));
            assert!(chunk.tags.iter().any(|t| t == "ctx:subsystem:cache"));
        }

        for id in &ids {
            let resolved = store
                .get_with_lifecycle(&tenant, &ChunkId::parse(id).unwrap())
                .await
                .unwrap()
                .expect("superseded chunk still present on disk");
            assert_eq!(resolved.status, ChunkStatus::Superseded);
            assert!(resolved.lifecycle.superseded_by.is_some());
        }

        let search = handle_memory_search(
            store.as_ref(),
            SearchParams {
                tenant_id: "t".to_string(),
                query: "tenant scoped keys".to_string(),
                project_id: Some(project.to_string()),
                k: 50,
                ..Default::default()
            },
        )
        .await
        .expect("search");
        let hits = hit_ids(&search);
        assert_eq!(hits.len(), 3, "got {hits:?}");
        for id in &ids {
            assert!(!hits.contains(id), "superseded source {id} leaked");
        }
        for c in &consolidated {
            assert!(hits.contains(&c.chunk_id.to_string()));
        }

        let with_superseded = handle_memory_search(
            store.as_ref(),
            SearchParams {
                tenant_id: "t".to_string(),
                query: "tenant scoped keys".to_string(),
                project_id: Some(project.to_string()),
                k: 50,
                include_superseded: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("search with superseded");
        assert!(hit_ids(&with_superseded).len() > 3);
    }

    /// Live smoke test: exercises the real consolidator CLI. Gated behind
    /// `--features live-llm` so the default suite stays hermetic.
    #[cfg(feature = "live-llm")]
    #[tokio::test]
    async fn live_consolidator_returns_valid_json() {
        use memd::consolidate::prompt::{build_consolidation_prompt, RegionChunk};
        use memd::consolidate::select::select_consolidator;

        let _env_guard = CONSOLIDATOR_ENV_LOCK.lock().await;
        let region = vec![
            RegionChunk {
                chunk_id: "c1".to_string(),
                chunk_type: "summary".to_string(),
                tags: vec!["kind:finish".to_string()],
                timestamp_created: 1,
                text: "Fixed the cache bug by using tenant-scoped keys.".to_string(),
                project_id: None,
            },
            RegionChunk {
                chunk_id: "c2".to_string(),
                chunk_type: "summary".to_string(),
                tags: vec!["kind:finish".to_string()],
                timestamp_created: 2,
                text: "Cache bug recurred; tenant-scoped keys are the fix.".to_string(),
                project_id: None,
            },
        ];
        let prompt = build_consolidation_prompt(&region);
        let consolidator = select_consolidator().expect("a consolidator backend");
        let raw = consolidator
            .consolidate(&prompt)
            .await
            .expect("live consolidation call");
        assert!(!raw.trim().is_empty(), "live response must be non-empty");
    }
}

#[cfg(unix)]
mod consolidate_review_cli {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::time::Duration;

    use memd::consolidate::journal::LineageRelation;
    use memd::consolidate::prompt::ConsolidatedEntry;
    use memd::consolidate::service::execute_consolidation_with_identity;
    use memd::consolidate::ConsolidatorIdentity;
    use memd::store::metadata::MetadataStore;
    use memd::store::persistent::{PersistentStore, PersistentStoreConfig};
    use memd::store::Store;
    use memd::types::{ChunkStatus, ChunkType, MemoryChunk, ProjectId, Source, TenantId};
    use serde_json::Value;

    fn memd_bin() -> &'static str {
        env!("CARGO_BIN_EXE_memd")
    }

    fn open_store(data_dir: &Path) -> PersistentStore {
        PersistentStore::open(PersistentStoreConfig {
            data_dir: data_dir.to_path_buf(),
            enable_dense_search: false,
            enable_hybrid_search: true,
            backfill_hnsw_on_startup: false,
            ..Default::default()
        })
        .unwrap()
    }

    fn write_scope(project_dir: &Path, tenant_id: &str, project_id: &str) {
        std::fs::create_dir_all(project_dir.join(".memd")).unwrap();
        std::fs::write(
            project_dir.join(".memd/project_scope.json"),
            serde_json::to_vec(&serde_json::json!({
                "tenant_id": tenant_id,
                "project_id": project_id,
                "interface": "cli",
                "cli_command": "memd",
                "agent_context_output": ".memd/context.md",
                "project_dir": project_dir,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    struct StagedRun {
        run_id: String,
        source_id: String,
        candidate_id: String,
        candidate_text: String,
    }

    async fn stage_run(
        store: &PersistentStore,
        tenant_id: &str,
        project_id: &str,
        label: &str,
    ) -> StagedRun {
        let tenant = TenantId::new(tenant_id).unwrap();
        let source = MemoryChunk::new(
            tenant.clone(),
            format!("source text and metadata for {label}"),
            ChunkType::Doc,
        )
        .with_project(ProjectId::from(project_id))
        .with_source(Source {
            path: Some(format!("notes/{label}.md")),
            ..Source::default()
        })
        .with_tags(vec![format!("source:{label}")]);
        let source_id = store.add(source).await.unwrap();
        let candidate_text = format!("candidate inspection token {label}");
        let staged = execute_consolidation_with_identity(
            store,
            &tenant,
            Some(project_id),
            &[ConsolidatedEntry {
                text: candidate_text.clone(),
                agent_action: format!("reuse {label} only with its source"),
                evidence: vec![source_id.to_string()],
                confidence: 0.91,
                supersedes: vec![source_id.to_string()],
                priority: 8,
            }],
            LineageRelation::Supersedes,
            &ConsolidatorIdentity {
                adapter: "review-test-adapter".to_string(),
                command: Some("review-test --fixed".to_string()),
                model: Some("review-test-model".to_string()),
                version: Some("1.2.3".to_string()),
            },
            &[],
            "review test prompt",
            "review test response",
            false,
        )
        .await
        .unwrap();
        StagedRun {
            run_id: staged.run_id.to_string(),
            source_id: source_id.to_string(),
            candidate_id: staged.candidate_chunk_ids[0].to_string(),
            candidate_text,
        }
    }

    fn cli(data_dir: &Path, cwd: &Path, args: &[&str]) -> Output {
        Command::new(memd_bin())
            .current_dir(cwd)
            .env("HOME", cwd)
            .arg("--data-dir")
            .arg(data_dir)
            .args(["--search-variant", "bm25-only"])
            .args(args)
            .output()
            .unwrap()
    }

    fn success_json(output: Output, label: &str) -> Value {
        assert!(
            output.status.success(),
            "{label} failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn assert_scope_failure(output: Output, label: &str) {
        assert!(
            !output.status.success(),
            "{label} unexpectedly succeeded: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("not found in requested scope"),
            "unexpected {label} error: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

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
        }
    }

    fn start_worker(data_dir: &Path, cwd: &Path) -> WorkerGuard {
        success_json(cli(data_dir, cwd, &["warm", "start"]), "start warm worker");
        WorkerGuard {
            data_dir: data_dir.to_path_buf(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn review_cli_is_scoped_read_only_and_routes_decisions_through_worker() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let project_dir = temp.path().join("target-project");
        write_scope(&project_dir, "target_tenant", "target_project");
        let store = open_store(&data_dir);

        let foreign = stage_run(&store, "foreign_tenant", "foreign_project", "foreign").await;
        tokio::time::sleep(Duration::from_millis(2)).await;
        let accepted = stage_run(&store, "target_tenant", "target_project", "accepted").await;
        tokio::time::sleep(Duration::from_millis(2)).await;
        let rejected = stage_run(&store, "target_tenant", "target_project", "rejected").await;

        let scoped_list = success_json(
            cli(
                &data_dir,
                &project_dir,
                &["consolidate-review", "--list", "--limit", "1"],
            ),
            "scoped list while writer active",
        );
        assert_eq!(scoped_list["count"], 1);
        assert_eq!(scoped_list["staged_runs"][0]["run_id"], accepted.run_id);

        let admin_list = success_json(
            cli(
                &data_dir,
                temp.path(),
                &["consolidate-review", "--list", "--limit", "10"],
            ),
            "unscoped administrative list",
        );
        assert_eq!(admin_list["count"], 3);
        assert_eq!(admin_list["staged_runs"][0]["run_id"], foreign.run_id);

        let wrong_scope_list = success_json(
            cli(
                &data_dir,
                &project_dir,
                &[
                    "consolidate-review",
                    "--list",
                    "--tenant-id",
                    "wrong_tenant",
                ],
            ),
            "wrong-scope list",
        );
        assert_eq!(wrong_scope_list["count"], 0);

        let inspection = success_json(
            cli(
                &data_dir,
                &project_dir,
                &["consolidate-review", &accepted.run_id],
            ),
            "inspection while writer active",
        );
        assert_eq!(inspection["run"]["state"], "validated");
        assert_eq!(
            inspection["run"]["consolidator"]["adapter"],
            "review-test-adapter"
        );
        assert_eq!(
            inspection["candidates"][0]["candidate"]["payload"]["status"],
            "candidate"
        );
        assert!(inspection["candidates"][0]["candidate"]["payload"]["text"]
            .as_str()
            .unwrap()
            .contains(&accepted.candidate_text));
        assert_eq!(
            inspection["sources"][0]["payload"]["source"]["path"],
            "notes/accepted.md"
        );
        assert_eq!(
            inspection["lineage"][0]["source_chunk_id"],
            accepted.source_id
        );
        assert_eq!(inspection["lineage"][0]["relation"], "supersedes");

        let candidate_get = success_json(
            cli(
                &data_dir,
                &project_dir,
                &[
                    "get",
                    "--tenant-id",
                    "target_tenant",
                    "--chunk-id",
                    &accepted.candidate_id,
                ],
            ),
            "ordinary candidate get",
        );
        assert!(candidate_get.is_null());

        let candidate_search = success_json(
            cli(
                &data_dir,
                &project_dir,
                &[
                    "search",
                    "--warm",
                    "off",
                    "--tenant-id",
                    "target_tenant",
                    "--project-id",
                    "target_project",
                    "--query",
                    &accepted.candidate_text,
                    "--k",
                    "10",
                ],
            ),
            "ordinary candidate search",
        );
        assert!(!candidate_search
            .to_string()
            .contains(&accepted.candidate_text));

        let tenant = TenantId::new("target_tenant").unwrap();
        assert_eq!(
            store
                .metadata()
                .get(
                    &tenant,
                    &memd::types::ChunkId::parse(&accepted.source_id).unwrap()
                )
                .unwrap()
                .unwrap()
                .status,
            ChunkStatus::Final
        );
        assert_eq!(
            store
                .metadata()
                .get(
                    &tenant,
                    &memd::types::ChunkId::parse(&accepted.candidate_id).unwrap()
                )
                .unwrap()
                .unwrap()
                .status,
            ChunkStatus::Candidate
        );
        assert_scope_failure(
            cli(
                &data_dir,
                &project_dir,
                &[
                    "consolidate-review",
                    &accepted.run_id,
                    "--tenant-id",
                    "wrong_tenant",
                ],
            ),
            "wrong-tenant inspection",
        );

        drop(store);
        assert_scope_failure(
            cli(
                &data_dir,
                &project_dir,
                &[
                    "consolidate-review",
                    &accepted.run_id,
                    "--project-id",
                    "wrong_project",
                    "--accept",
                    "--warm",
                    "off",
                ],
            ),
            "wrong-project decision",
        );

        let _worker = start_worker(&data_dir, &project_dir);
        let accepted_result = success_json(
            cli(
                &data_dir,
                &project_dir,
                &[
                    "consolidate-review",
                    &accepted.run_id,
                    "--accept",
                    "--warm",
                    "required",
                ],
            ),
            "accept through worker",
        );
        assert_eq!(accepted_result["state"], "committed");

        let rejected_result = success_json(
            cli(
                &data_dir,
                &project_dir,
                &[
                    "consolidate-review",
                    &rejected.run_id,
                    "--reject",
                    "--warm",
                    "required",
                ],
            ),
            "reject through worker",
        );
        assert_eq!(rejected_result["state"], "rejected");

        let post_decision = success_json(
            cli(
                &data_dir,
                &project_dir,
                &["consolidate-review", &rejected.run_id],
            ),
            "inspection while warm worker active",
        );
        assert_eq!(post_decision["run"]["state"], "rejected");
        assert_eq!(
            post_decision["candidates"][0]["candidate"]["payload"]["status"],
            "error"
        );
    }
}

mod event_consolidation_contract {
    use memd::store::metadata::MetadataStore;
    use memd::types::{ChunkId, ChunkStatus};
    use serde_json::{json, Value};

    use crate::common::*;

    fn result_has_tags(result: &Value, required: &[&str]) -> bool {
        let Some(observed) = result["tags"].as_array() else {
            return required.is_empty();
        };
        required.iter().all(|required_tag| {
            observed
                .iter()
                .any(|observed_tag| observed_tag.as_str() == Some(*required_tag))
        })
    }

    #[tokio::test]
    async fn episode_consolidation_atomic_supersession_and_scope_boundaries() {
        let (server, _tmp) = test_server().await;

        // 1. Single project scope supersedes sources atomically and inherits project_id.
        let mut atomic_sources = Vec::new();
        for text in ["episode alpha", "episode beta"] {
            let r = call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "episode_atomic",
                    "project_id": "p",
                    "episode_id": "e1",
                    "text": text,
                    "type": "doc"
                }),
            )
            .await;
            atomic_sources.push(
                parse_result_text(&r)["chunk_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let body = parse_result_text(
            &call_tool(
                &server,
                "memory.consolidate_episode",
                json!({
                    "tenant_id": "episode_atomic",
                    "episode_id": "e1",
                    "retain_source_chunks": false
                }),
            )
            .await,
        );
        assert_eq!(body["source_chunk_count"], 2);
        assert!(!body["run_id"].as_str().unwrap().is_empty());
        let t_atomic = tenant("episode_atomic");
        let summary_id = ChunkId::parse(body["summary_chunk_id"].as_str().unwrap()).unwrap();
        let summary = server
            .store()
            .metadata()
            .get(&t_atomic, &summary_id)
            .unwrap()
            .unwrap();
        assert_eq!(summary.status, ChunkStatus::Final);
        assert_eq!(summary.project_id.as_deref(), Some("p"));
        for source_id in atomic_sources {
            let src = server
                .store()
                .metadata()
                .get(&t_atomic, &ChunkId::parse(&source_id).unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(src.status, ChunkStatus::Superseded);
            assert_eq!(src.lifecycle.superseded_by.as_ref(), Some(&summary_id));
        }

        // 2. Mixed projects refuse source removal and keep sources Final.
        let mut mixed_sources = Vec::new();
        for (project_id, text) in [("p", "episode p"), ("q", "episode q")] {
            let r = call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": "episode_mixed",
                    "project_id": project_id,
                    "episode_id": "e1",
                    "text": text,
                    "type": "doc"
                }),
            )
            .await;
            mixed_sources.push(
                parse_result_text(&r)["chunk_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let mixed_resp = call_tool(
            &server,
            "memory.consolidate_episode",
            json!({
                "tenant_id": "episode_mixed",
                "episode_id": "e1",
                "retain_source_chunks": false
            }),
        )
        .await;
        assert!(
            mixed_resp.get("error").is_some(),
            "unexpected success: {mixed_resp}"
        );
        let t_mixed = tenant("episode_mixed");
        for source_id in mixed_sources {
            assert_eq!(
                server
                    .store()
                    .metadata()
                    .get(&t_mixed, &ChunkId::parse(&source_id).unwrap())
                    .unwrap()
                    .unwrap()
                    .status,
                ChunkStatus::Final
            );
        }

        // 3. Unscoped sources supersede cleanly and keep summary unscoped.
        let add = call_tool(
            &server,
            "memory.add",
            json!({
                "tenant_id": "episode_unscoped",
                "episode_id": "e1",
                "text": "unscoped episode fact",
                "type": "doc"
            }),
        )
        .await;
        let unscoped_src =
            ChunkId::parse(parse_result_text(&add)["chunk_id"].as_str().unwrap()).unwrap();
        let unscoped_body = parse_result_text(
            &call_tool(
                &server,
                "memory.consolidate_episode",
                json!({
                    "tenant_id": "episode_unscoped",
                    "episode_id": "e1",
                    "retain_source_chunks": false
                }),
            )
            .await,
        );
        let unscoped_summary =
            ChunkId::parse(unscoped_body["summary_chunk_id"].as_str().unwrap()).unwrap();
        let t_unscoped = tenant("episode_unscoped");
        assert_eq!(
            server
                .store()
                .metadata()
                .get(&t_unscoped, &unscoped_src)
                .unwrap()
                .unwrap()
                .status,
            ChunkStatus::Superseded
        );
        let summary = server
            .store()
            .metadata()
            .get(&t_unscoped, &unscoped_summary)
            .unwrap()
            .unwrap();
        assert_eq!(summary.status, ChunkStatus::Final);
        assert!(summary.project_id.is_none());
    }

    #[tokio::test]
    async fn conversation_event_tags_survive_add_and_search() {
        let (server, _tmp) = test_server().await;
        let tenant_id = "event_contract";
        let project_id = "structmem_contract";
        let episode_id = "session_2026_04_24";
        let event_tag = "event:session_2026_04_24_turn_1";

        for (text, entry_tag, speaker) in [
            (
                "aurora bridge alpha factual entry: Caroline attended Pride Fest in 2022.",
                "entry:factual",
                "speaker:caroline",
            ),
            (
                "aurora bridge alpha relational entry: Melanie was interested in the same Pride Fest event.",
                "entry:relational",
                "speaker:melanie",
            ),
        ] {
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add",
                    json!({
                        "tenant_id": tenant_id,
                        "project_id": project_id,
                        "episode_id": episode_id,
                        "text": text,
                        "type": "doc",
                        "mode": "conversation",
                        "tags": [event_tag, entry_tag, speaker, "turn:1"]
                    }),
                )
                .await,
            );
        }

        let body = parse_result_text(
            &call_tool(
                &server,
                "memory.search",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": project_id,
                    "query": "aurora bridge alpha",
                    "k": 5,
                    "filters": { "episode_id": episode_id }
                }),
            )
            .await,
        );
        let results = body["results"].as_array().expect("results array");
        assert!(results.iter().any(|r| {
            r["episode_id"].as_str() == Some(episode_id)
                && result_has_tags(r, &[event_tag, "entry:factual"])
        }));
        assert!(results.iter().any(|r| {
            r["episode_id"].as_str() == Some(episode_id)
                && result_has_tags(r, &[event_tag, "entry:relational"])
        }));
    }

    #[tokio::test]
    async fn search_with_event_sibling_expansion_returns_factual_and_relational_siblings() {
        let (server, _tmp) = test_server().await;
        let tenant_id = "event_contract_expand";
        let project_id = "structmem_contract";
        let episode_id = "session_expand";
        let event_tag = "event:session_expand_turn_1";

        let factual_id = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": project_id,
                    "episode_id": episode_id,
                    "text": "solstice factual entry: Caroline attended Pride Fest in 2022.",
                    "type": "doc",
                    "mode": "conversation",
                    "tags": [event_tag, "entry:factual"]
                }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();

        let relational_id = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": project_id,
                    "episode_id": episode_id,
                    "text": "relational entry: Melanie showed interest in Caroline's Pride Fest memory.",
                    "type": "doc",
                    "mode": "conversation",
                    "tags": [event_tag, "entry:relational"]
                }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();

        let cross_project_id = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": "other_project",
                    "episode_id": episode_id,
                    "text": "cross-project entry sharing the event tag but outside the request scope.",
                    "type": "doc",
                    "mode": "conversation",
                    "tags": [event_tag, "entry:relational"]
                }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();

        let body = parse_result_text(
            &call_tool(
                &server,
                "memory.search",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": project_id,
                    "query": "solstice",
                    "k": 1,
                    "expand_event_siblings": true
                }),
            )
            .await,
        );
        let first = body["results"]
            .as_array()
            .and_then(|results| results.first())
            .expect("first result");
        let sibling_ids: Vec<&str> = first["expanded_siblings"]
            .as_array()
            .expect("expanded_siblings array")
            .iter()
            .filter_map(|sibling| sibling["chunk_id"].as_str())
            .collect();

        assert!(
            sibling_ids.contains(&factual_id.as_str())
                || first["chunk_id"].as_str() == Some(factual_id.as_str()),
            "expanded result must include the factual source: {body}"
        );
        assert!(
            sibling_ids.contains(&relational_id.as_str())
                || first["chunk_id"].as_str() == Some(relational_id.as_str()),
            "expanded result must include the relational sibling: {body}"
        );
        assert!(
            !sibling_ids.contains(&cross_project_id.as_str()),
            "expanded siblings must not cross project boundaries: {body}"
        );
    }

    #[tokio::test]
    #[ignore = "phase 3 acceptance: enable after memory.prepare_event_consolidation is implemented"]
    async fn prepare_event_consolidation_returns_deterministic_grounded_packet() {
        let (server, _tmp) = test_server().await;
        let tenant_id = "event_contract_prepare";
        let project_id = "structmem_contract";

        for (episode_id, event_tag, text) in [
            (
                "recent_session",
                "event:recent_session_turn_1",
                "ember factual entry: Caroline described attending Pride Fest in 2022.",
            ),
            (
                "recent_session",
                "event:recent_session_turn_1",
                "ember relational entry: Melanie connected the Pride Fest story to Caroline.",
            ),
            (
                "historical_session",
                "event:historical_session_turn_9",
                "historical entry: Caroline and Melanie discussed festival plans.",
            ),
        ] {
            parse_result_text(
                &call_tool(
                    &server,
                    "memory.add",
                    json!({
                        "tenant_id": tenant_id,
                        "project_id": project_id,
                        "episode_id": episode_id,
                        "text": text,
                        "type": "doc",
                        "mode": "conversation",
                        "tags": [event_tag, "entry:factual"]
                    }),
                )
                .await,
            );
        }

        let args = json!({
            "tenant_id": tenant_id,
            "project_id": project_id,
            "episode_id": "recent_session",
            "buffer_limit": 60,
            "seed_k": 15,
            "include_existing_syntheses": true
        });
        let first = parse_result_text(
            &call_tool(&server, "memory.prepare_event_consolidation", args.clone()).await,
        );
        let second = parse_result_text(
            &call_tool(&server, "memory.prepare_event_consolidation", args).await,
        );

        assert_eq!(first, second, "packet must be deterministic for fixed data");
        assert!(
            first["buffer"]
                .as_array()
                .map(|buffer| !buffer.is_empty())
                .unwrap_or(false),
            "packet must include recent episode buffer: {first}"
        );
        assert!(
            first["expanded_events"]
                .as_array()
                .map(|events| {
                    events.iter().all(|event| {
                        event["source_chunk_ids"]
                            .as_array()
                            .map(|ids| !ids.is_empty())
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false),
            "every expanded event must carry source_chunk_ids: {first}"
        );
    }

    #[tokio::test]
    #[ignore = "phase 4 acceptance: enable after memory.commit_event_synthesis is implemented"]
    async fn commit_event_synthesis_rejects_empty_source_set() {
        let (server, _tmp) = test_server().await;
        let response = call_tool(
            &server,
            "memory.commit_event_synthesis",
            json!({
                "tenant_id": "event_contract_commit",
                "project_id": "structmem_contract",
                "episode_id": "session_commit",
                "agent_id": "codex",
                "summary": "Unsupported synthesis",
                "content": "Facts:\nUnsupported claim.",
                "source_chunk_ids": []
            }),
        )
        .await;
        let (_code, message) = parse_error(&response).expect("error envelope");
        assert!(
            message.to_lowercase().contains("source_chunk_ids"),
            "empty source set must be rejected with a source-specific error: {message}"
        );
    }

    #[tokio::test]
    #[ignore = "phase 4 acceptance: enable after memory.commit_event_synthesis is implemented"]
    async fn commit_event_synthesis_rejects_cross_project_sources() {
        let (server, _tmp) = test_server().await;
        let tenant_id = "event_contract_scope";

        let source_id = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": "alpha",
                    "episode_id": "session_scope",
                    "text": "scope source chunk",
                    "type": "doc",
                    "mode": "conversation",
                    "tags": ["event:session_scope_turn_1", "entry:factual"]
                }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();

        let response = call_tool(
            &server,
            "memory.commit_event_synthesis",
            json!({
                "tenant_id": tenant_id,
                "project_id": "beta",
                "episode_id": "session_scope",
                "agent_id": "codex",
                "summary": "Cross-project synthesis",
                "content": "Facts:\nThis should not commit.",
                "source_chunk_ids": [source_id]
            }),
        )
        .await;
        let (_code, message) = parse_error(&response).expect("error envelope");
        assert!(
            message.to_lowercase().contains("project"),
            "cross-project source must be rejected with a scope error: {message}"
        );
    }

    #[tokio::test]
    #[ignore = "phase 5 acceptance: enable after event synthesis retrieval mode is implemented"]
    async fn committed_event_synthesis_is_searchable_and_provenance_marked() {
        let (server, _tmp) = test_server().await;
        let tenant_id = "event_contract_synthesis";
        let project_id = "structmem_contract";
        let episode_id = "session_synthesis";

        let source_id = parse_result_text(
            &call_tool(
                &server,
                "memory.add",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": project_id,
                    "episode_id": episode_id,
                    "text": "Caroline and Melanie discussed attending Pride Fest together.",
                    "type": "doc",
                    "mode": "conversation",
                    "tags": ["event:session_synthesis_turn_1", "entry:factual"]
                }),
            )
            .await,
        )["chunk_id"]
            .as_str()
            .unwrap()
            .to_string();

        parse_result_text(
            &call_tool(
                &server,
                "memory.commit_event_synthesis",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": project_id,
                    "episode_id": episode_id,
                    "agent_id": "codex",
                    "summary": "Pride Fest relationship synthesis",
                    "content": "Facts:\nCaroline and Melanie likely attended Pride Fest together.\nUncertainty:\nThe relation is inferred from adjacent event entries.",
                    "source_chunk_ids": [source_id],
                    "parameters": { "seed_k": 15, "buffer_limit": 60, "model": "agent-owned" }
                }),
            )
            .await,
        );

        let body = parse_result_text(
            &call_tool(
                &server,
                "memory.search",
                json!({
                    "tenant_id": tenant_id,
                    "project_id": project_id,
                    "query": "attended pride fest together",
                    "mode": "event_synthesis",
                    "k": 3
                }),
            )
            .await,
        );
        let synthesis = body["results"]
            .as_array()
            .and_then(|results| results.first())
            .expect("synthesis search result");
        assert_eq!(synthesis["chunk_type"].as_str(), Some("summary"));
        assert_eq!(synthesis["promotion_state"].as_str(), Some("summarized"));
        let source_tag = format!("source_chunk:{source_id}");
        assert!(
            result_has_tags(
                synthesis,
                &[
                    "entry:synthesis",
                    "event_synthesis:true",
                    source_tag.as_str()
                ]
            ),
            "synthesis result must expose derived/provenance tags: {body}"
        );
        assert_eq!(
            synthesis["source"]["tool_name"].as_str(),
            Some("memory.commit_event_synthesis")
        );
    }
}

mod dream_maintenance_contract {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use memd::index::sparse::SparseIndex;
    use memd::store::metadata::MetadataStore;
    use serde_json::{json, Value};

    use crate::common::*;

    async fn add_digest_projection_on<S: memd::store::Store>(
        server: &Arc<TestServer<S>>,
        tenant: &str,
        project: &str,
        text: &str,
    ) -> String {
        let resp = call_tool(
            server,
            "memory.add",
            json!({
                "tenant_id": tenant,
                "project_id": project,
                "text": text,
                "type": "summary",
                "tags": ["task:kind:digest", "task:projection:digest"]
            }),
        )
        .await;
        parse_result_text(&resp)["chunk_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn dream_on<S: memd::store::Store>(
        server: &Arc<TestServer<S>>,
        tenant: &str,
        project: &str,
        dry_run: bool,
    ) -> Value {
        let resp = call_tool(
            server,
            "memory.dream",
            json!({
                "tenant_id": tenant,
                "project_id": project,
                "dry_run": dry_run,
                "physical": {
                    "run_store_compaction": false,
                    "prune_sparse_index": false
                }
            }),
        )
        .await;
        parse_result_text(&resp)
    }

    async fn dream_with_physical_on<S: memd::store::Store>(
        server: &Arc<TestServer<S>>,
        tenant: &str,
        project: &str,
        physical: Value,
    ) -> Value {
        let resp = call_tool(
            server,
            "memory.dream",
            json!({
                "tenant_id": tenant,
                "project_id": project,
                "dry_run": false,
                "physical": physical
            }),
        )
        .await;
        parse_result_text(&resp)
    }

    async fn search_ids_on<S: memd::store::Store>(
        server: &Arc<TestServer<S>>,
        tenant: &str,
        project: &str,
        query: &str,
        include_superseded: bool,
    ) -> Vec<String> {
        let resp = call_tool(
            server,
            "memory.search",
            json!({
                "tenant_id": tenant,
                "project_id": project,
                "query": query,
                "k": 10,
                "include_superseded": include_superseded,
                "include_history": include_superseded
            }),
        )
        .await;
        parse_result_text(&resp)["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["chunk_id"].as_str().map(str::to_string))
            .collect()
    }

    #[tokio::test]
    async fn dream_dry_run_apply_idempotency_and_health_metrics() {
        let (server, _tmp) = test_server().await;
        let tenant = "dream_lifecycle_t";
        let project = "dream_lifecycle_p";
        let text = "duplicate digest sentinel lifecycle";
        let old = add_digest_projection_on(&server, tenant, project, text).await;
        let survivor = add_digest_projection_on(&server, tenant, project, text).await;

        let before_health = parse_result_text(
            &call_tool(
                &server,
                "memory.health",
                json!({ "tenant_id": tenant, "project_id": project }),
            )
            .await,
        );
        assert!(
            before_health["duplicates"]["duplicate_row_ratio"]
                .as_f64()
                .unwrap()
                > 0.0
        );
        assert_eq!(
            search_ids_on(&server, tenant, project, "sentinel", false)
                .await
                .len(),
            2
        );

        // 1. Dry-run plans without mutating.
        let dry = dream_on(&server, tenant, project, true).await;
        assert_eq!(dry["status"], "dry_run");
        assert_eq!(dry["planned_actions"].as_array().unwrap().len(), 1);
        assert_eq!(dry["applied_actions"].as_array().unwrap().len(), 0);
        assert!(
            dry["reclaimed"]["estimated_hidden_payload_bytes"]
                .as_u64()
                .unwrap()
                > 0
        );
        let after_dry = search_ids_on(&server, tenant, project, "sentinel", false).await;
        assert_eq!(after_dry.len(), 2);
        assert!(after_dry.contains(&old));
        assert!(after_dry.contains(&survivor));

        // 2. Apply retires duplicate projection and improves health metrics.
        let applied = dream_on(&server, tenant, project, false).await;
        assert_eq!(applied["status"], "completed");
        assert_eq!(applied["applied_actions"].as_array().unwrap().len(), 1);
        let visible = search_ids_on(&server, tenant, project, "sentinel", false).await;
        assert_eq!(visible, vec![survivor.clone()]);
        let all = search_ids_on(&server, tenant, project, "sentinel", true).await;
        assert_eq!(all.len(), 2);
        assert!(all.contains(&old));
        assert!(all.contains(&survivor));

        let before_ratio = applied["before"]["health"]["duplicates"]["duplicate_row_ratio"]
            .as_f64()
            .unwrap();
        let after_ratio = applied["after"]["health"]["duplicates"]["duplicate_row_ratio"]
            .as_f64()
            .unwrap();
        assert!(before_ratio > after_ratio);
        assert_eq!(
            applied["after"]["health"]["duplicates"]["duplicate_row_count"]
                .as_u64()
                .unwrap(),
            0
        );
        assert!(
            applied["reclaimed"]["estimated_hidden_payload_bytes"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(applied["after"]["health"]["counts"]["superseded_chunks"], 1);
        assert_eq!(applied["after"]["health"]["counts"]["history_chunks"], 1);

        // 3. Re-running apply is idempotent.
        let second = dream_on(&server, tenant, project, false).await;
        assert_eq!(second["planned_actions"].as_array().unwrap().len(), 0);
        assert_eq!(second["applied_actions"].as_array().unwrap().len(), 0);
        assert!(second["summary_artifacts"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dream_preserves_canonical_evidence_creates_traceable_report_and_respects_project_scope(
    ) {
        let (server, _tmp) = test_server().await;
        let tenant = "dream_scope_report_t";
        let start = call_tool(
            &server,
            "task.start",
            json!({
                "tenant_id": tenant,
                "project_id": "project_a",
                "goal": "seed canonical evidence and protect it",
                "agent_id": "tester"
            }),
        )
        .await;
        let task_id = parse_result_text(&start)["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        let mut evidence_ids = Vec::new();
        for _ in 0..2 {
            let ev = call_tool(
                &server,
                "task.add_evidence",
                json!({
                    "tenant_id": tenant,
                    "project_id": "project_a",
                    "task_id": task_id.clone(),
                    "summary": "same canonical evidence summary",
                    "evidence_kind": "contract",
                    "supports_claim": true,
                    "agent_id": "tester"
                }),
            )
            .await;
            evidence_ids.push(
                parse_result_text(&ev)["artifact_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }

        let text = "duplicate digest sentinel scope";
        add_digest_projection_on(&server, tenant, "project_a", text).await;
        add_digest_projection_on(&server, tenant, "project_a", text).await;
        add_digest_projection_on(&server, tenant, "project_b", text).await;
        add_digest_projection_on(&server, tenant, "project_b", text).await;

        let report = dream_on(&server, tenant, "project_a", false).await;
        assert_eq!(report["applied_actions"].as_array().unwrap().len(), 1);
        assert!(report["summary_artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id.as_str().unwrap().contains("dream_report")));

        // Scope isolation: project_a reduced to 1, project_b untouched with 2.
        assert_eq!(
            search_ids_on(&server, tenant, "project_a", "scope", false)
                .await
                .len(),
            1
        );
        assert_eq!(
            search_ids_on(&server, tenant, "project_b", "scope", false)
                .await
                .len(),
            2
        );

        // Canonical evidence is never retired by default.
        let evidence_search = parse_result_text(
            &call_tool(
                &server,
                "artifact.search",
                json!({
                    "tenant_id": tenant,
                    "query": "same canonical evidence summary",
                    "filters": { "project_id": "project_a", "artifact_kind": "evidence" },
                    "k": 10
                }),
            )
            .await,
        );
        assert_eq!(evidence_search["results"].as_array().unwrap().len(), 2);

        // Takeaway dream_report links back to canonical evidence.
        let report_search = parse_result_text(
            &call_tool(
                &server,
                "artifact.search",
                json!({
                    "tenant_id": tenant,
                    "query": "Dream maintenance report",
                    "filters": {
                        "project_id": "project_a",
                        "artifact_kind": "digest",
                        "artifact_role": "dream_report"
                    },
                    "k": 5
                }),
            )
            .await,
        );
        let result = &report_search["results"].as_array().unwrap()[0];
        assert_eq!(result["trust_tier"], "compiled_digest_hint");
        let related = result["artifact"]["related_artifact_ids"]
            .as_array()
            .unwrap();
        assert!(
            related
                .iter()
                .any(|id| id.as_str() == Some(evidence_ids[0].as_str())),
            "dream_report should link to source evidence {}; got {related:?}",
            evidence_ids[0]
        );
    }

    #[tokio::test]
    async fn dream_skips_unreadable_projection_payloads() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let tenant_str = "dream_unreadable_t";
        let project = "dream_unreadable_p";
        let text = "duplicate digest unreadable segment sentinel";
        let first_chunk_id: String;

        {
            let store = persistent_store(tmp.path()).await;
            let server = Arc::new(TestServer::new(
                memd::config::Config {
                    data_dir: tmp.path().to_path_buf(),
                    ..Default::default()
                },
                store,
            ));
            first_chunk_id = add_digest_projection_on(&server, tenant_str, project, text).await;
            add_digest_projection_on(&server, tenant_str, project, text).await;
        }

        let recovered_segment_id = {
            let store = persistent_store(tmp.path()).await;
            let chunk_id = memd::types::ChunkId::parse(&first_chunk_id).unwrap();
            store
                .metadata()
                .get(&tenant(tenant_str), &chunk_id)
                .unwrap()
                .unwrap()
                .segment_id
        };

        let segment_dir = tmp
            .path()
            .join("tenants")
            .join(tenant_str)
            .join("segments")
            .join(format!("seg_{recovered_segment_id:06}"));
        let _ = std::fs::remove_file(segment_dir.join("meta"));
        let _ = std::fs::remove_file(segment_dir.join("payload.idx"));

        let store = persistent_store(tmp.path()).await;
        let server = Arc::new(TestServer::new(
            memd::config::Config {
                data_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
            store,
        ));
        let report = dream_on(&server, tenant_str, project, true).await;
        assert_eq!(report["status"], "dry_run");
        assert_eq!(report["planned_actions"].as_array().unwrap().len(), 0);
        assert_eq!(report["applied_actions"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn dream_physical_compaction_prunes_sparse_index_after_retirement() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            memd::store::persistent::PersistentStore::open(
                memd::store::persistent::PersistentStoreConfig {
                    data_dir: tmp.path().to_path_buf(),
                    enable_dense_search: false,
                    enable_hybrid_search: true,
                    backfill_hnsw_on_startup: false,
                    ..Default::default()
                },
            )
            .expect("persistent store"),
        );
        let server = Arc::new(TestServer::new(
            memd::config::Config {
                data_dir: tmp.path().to_path_buf(),
                ..Default::default()
            },
            store,
        ));
        let tenant_str = "dream_sparse_t";
        let project = "dream_sparse_p";
        let text = "duplicate digest sparseprune sentinel";
        let first = add_digest_projection_on(&server, tenant_str, project, text).await;
        let second = add_digest_projection_on(&server, tenant_str, project, text).await;

        let tenant_id = tenant(tenant_str);
        let sparse = server
            .store()
            .sparse_index()
            .expect("test persistent store has sparse index");
        for chunk_id in [&first, &second] {
            sparse
                .insert(
                    &tenant_id,
                    &memd::types::ChunkId::parse(chunk_id).unwrap(),
                    &[text.to_string()],
                )
                .unwrap();
        }
        let before_ids: BTreeSet<_> = sparse
            .search(&tenant_id, "sparseprune", 10)
            .unwrap()
            .into_iter()
            .map(|hit| hit.chunk_id.to_string())
            .collect();
        assert_eq!(before_ids.len(), 2);

        let report = dream_with_physical_on(
            &server,
            tenant_str,
            project,
            json!({
                "run_store_compaction": false,
                "prune_sparse_index": true
            }),
        )
        .await;
        assert_eq!(report["physical"]["sparse_pruned_chunks"], 1);
        let retired = report["applied_actions"][0]["chunk_id"].as_str().unwrap();

        let after_ids: BTreeSet<_> = sparse
            .search(&tenant_id, "sparseprune", 10)
            .unwrap()
            .into_iter()
            .map(|hit| hit.chunk_id.to_string())
            .collect();
        assert_eq!(after_ids.len(), 1);
        assert!(!after_ids.contains(retired));
    }

    #[tokio::test]
    async fn dream_metadata_vacuum_and_blocked_segment_rewrite() {
        let (server, _tmp) = test_server().await;

        // 1. Metadata vacuum warns about append-only segment bytes and reports 0 metadata bytes.
        let t_vac = "dream_vacuum_t";
        let p_vac = "dream_vacuum_p";
        let vac_text = "duplicate digest vacuum sentinel";
        add_digest_projection_on(&server, t_vac, p_vac, vac_text).await;
        add_digest_projection_on(&server, t_vac, p_vac, vac_text).await;

        let vac = dream_with_physical_on(
            &server,
            t_vac,
            p_vac,
            json!({
                "run_store_compaction": false,
                "prune_sparse_index": false,
                "vacuum_metadata": true
            }),
        )
        .await;
        assert_eq!(vac["physical"]["metadata_vacuum_ran"], true);
        assert_eq!(vac["reclaimed"]["metadata_bytes"].as_u64().unwrap(), 0);
        assert!(
            vac["reclaimed"]["estimated_hidden_payload_bytes"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert!(vac["warnings"].as_array().unwrap().iter().any(|warning| {
            warning
                .as_str()
                .unwrap()
                .contains("did not reclaim append-only segment bytes")
        }));

        // 2. Segment rewrite is blocked and leaves both chunks unhidden.
        let t_rw = "dream_rewrite_t";
        let p_rw = "dream_rewrite_p";
        let rw_text = "duplicate digest sentinel rewrite";
        let first = add_digest_projection_on(&server, t_rw, p_rw, rw_text).await;
        let second = add_digest_projection_on(&server, t_rw, p_rw, rw_text).await;

        let rw = dream_with_physical_on(
            &server,
            t_rw,
            p_rw,
            json!({
                "rewrite_segments": true,
                "run_store_compaction": false,
                "prune_sparse_index": false
            }),
        )
        .await;
        assert_eq!(rw["status"], "blocked");
        assert_eq!(rw["applied_actions"].as_array().unwrap().len(), 0);
        assert!(rw["planned_actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["kind"] == "rewrite_segments_unsupported"));
        for chunk_id in [first, second] {
            let payload = parse_result_text(
                &call_tool(
                    &server,
                    "memory.get",
                    json!({ "tenant_id": t_rw, "chunk_id": chunk_id }),
                )
                .await,
            );
            assert_eq!(payload["found"], true);
            assert!(payload.get("hidden").is_none());
        }
    }
}
