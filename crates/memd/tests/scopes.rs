//! Consolidated project-scope fallback, auto-scope safety, and in-band
//! `scope_status` integration tests.

mod common;

mod fallback {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::{json, Value};
    use tempfile::tempdir;

    fn memd_bin() -> &'static str {
        env!("CARGO_BIN_EXE_memd")
    }

    fn nonce() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos()
    }

    fn command(home: &Path, data_dir: &Path, cwd: &Path) -> Command {
        let mut command = Command::new(memd_bin());
        command
            .env("HOME", home)
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "10000")
            .env("MEMD_DEFAULT_TENANT", "scope_tenant")
            .arg("--data-dir")
            .arg(data_dir)
            .current_dir(cwd);
        command
    }

    fn assert_success(output: Output, label: &str) -> Output {
        assert!(
            output.status.success(),
            "{label} failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        output
    }

    fn assert_failure(output: Output, label: &str) -> Output {
        assert!(
            !output.status.success(),
            "{label} unexpectedly succeeded: stdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        output
    }

    fn unscoped_project(tmp: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let home = tmp.join("home");
        let data_dir = tmp.join("data");
        let project_dir = tmp.join("scoped_project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        (home, data_dir, project_dir)
    }

    fn assert_scope_created_by_first_add(project_dir: &Path) {
        let scope = project_dir.join(".memd/project_scope.json");
        assert!(
            scope.is_file(),
            "the first add must create {}",
            scope.display()
        );
        let parsed: Value = serde_json::from_slice(&std::fs::read(&scope).unwrap()).unwrap();
        assert_eq!(parsed["tenant_id"], "scope_tenant");
        assert_eq!(parsed["project_id"], "scoped_project");
    }

    fn add_text(home: &Path, data_dir: &Path, cwd: &Path, text: &str, extra: &[&str]) -> Output {
        let mut command = command(home, data_dir, cwd);
        command.args([
            "add",
            "--warm",
            "off",
            "--chunk-type",
            "summary",
            "--tags",
            "kind:evidence",
        ]);
        command.args(extra);
        command.arg("--text").arg(text);
        command.output().expect("run memd add")
    }

    fn search(home: &Path, data_dir: &Path, cwd: &Path, query: &str) -> Output {
        command(home, data_dir, cwd)
            .args([
                "search", "--warm", "off", "--query", query, "--k", "5", "--format", "json",
            ])
            .output()
            .expect("run memd search")
    }

    fn report(home: &Path, data_dir: &Path, cwd: &Path) -> Output {
        command(home, data_dir, cwd)
            .args([
                "report", "--warm", "off", "--format", "json", "--since", "24h",
            ])
            .output()
            .expect("run memd report")
    }

    fn stats_total(home: &Path, data_dir: &Path, cwd: &Path, tenant_id: &str) -> u64 {
        let output = assert_success(
            command(home, data_dir, cwd)
                .args(["stats", "--tenant-id", tenant_id])
                .output()
                .expect("run memd stats"),
            "stats",
        );
        let parsed: Value = serde_json::from_slice(&output.stdout).expect("stats JSON");
        parsed["total_chunks"].as_u64().unwrap_or(0)
    }

    fn write_scope(project_dir: &Path, tenant_id: &str, project_id: &str) {
        let memd_dir = project_dir.join(".memd");
        std::fs::create_dir_all(&memd_dir).unwrap();
        let scope = json!({
            "tenant_id": tenant_id,
            "project_id": project_id,
            "read_tenants": [tenant_id],
            "interface": "cli",
            "cli_command": "memd",
            "agent_context_output": ".memd/context.md",
            "project_dir": project_dir.display().to_string(),
        });
        std::fs::write(
            memd_dir.join("project_scope.json"),
            format!("{}\n", serde_json::to_string_pretty(&scope).unwrap()),
        )
        .unwrap();
    }

    #[test]
    fn scoped_project_commands_and_nested_cwd_fall_back_to_project_scope() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, project_dir) = unscoped_project(tmp.path());
        let nested = project_dir.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();

        let token = format!("scope_fallback_{}", nonce());
        let text = format!("Validated scope fallback retrieval token {token}.");
        assert_success(add_text(&home, &data_dir, &project_dir, &text, &[]), "add");
        assert_scope_created_by_first_add(&project_dir);

        for (label, cwd) in [("root search", &project_dir), ("nested search", &nested)] {
            let output = assert_success(search(&home, &data_dir, cwd, &token), label);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains(&token), "{label}: {stdout}");
        }

        assert_success(report(&home, &data_dir, &project_dir), "report");
    }

    #[test]
    fn missing_scope_fails_with_actionable_error() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&home).unwrap();

        let output = assert_failure(
            add_text(
                &home,
                &data_dir,
                &home,
                "This add should fail before writing because no tenant can be resolved.",
                &[],
            ),
            "add without scope",
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr
                .contains("no --tenant-id given and no .memd/project_scope.json found upward from"),
            "{stderr}"
        );
    }

    #[test]
    fn flagless_search_uses_planned_ids_without_creating_scope() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, project_dir) = unscoped_project(tmp.path());
        let writer_dir = tmp.path().join("other_checkout");
        std::fs::create_dir_all(&writer_dir).unwrap();

        // Empty store: returns nothing and creates no .memd directory.
        let empty = assert_success(
            search(&home, &data_dir, &project_dir, "anything"),
            "search without scope",
        );
        let results: Value = serde_json::from_slice(&empty.stdout).expect("search JSON");
        let hits = results
            .get("results")
            .and_then(Value::as_array)
            .or_else(|| results.as_array())
            .expect("search results array");
        assert!(hits.is_empty(), "{results}");
        assert!(!project_dir.join(".memd").exists());

        // Another checkout writes under the tenant/project derived by `project_dir`.
        let token = format!("planned_scope_token_{}", nonce());
        let text =
            format!("Validated that a flagless read finds rows under the planned ids {token}.");
        assert_success(
            add_text(
                &home,
                &data_dir,
                &writer_dir,
                &text,
                &[
                    "--tenant-id",
                    "scope_tenant",
                    "--project-id",
                    "scoped_project",
                ],
            ),
            "add from the other checkout",
        );

        let found = assert_success(search(&home, &data_dir, &project_dir, &token), "search");
        assert!(String::from_utf8_lossy(&found.stdout).contains(&token));
        assert!(!project_dir.join(".memd").exists());
        assert!(!writer_dir.join(".memd").exists());
    }

    #[test]
    fn flagless_search_fails_with_the_reason_when_no_scope_may_be_planned() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, project_dir) = unscoped_project(tmp.path());

        let output = assert_failure(
            command(&home, &data_dir, &project_dir)
                .env("MEMD_AUTO_SCOPE", "0")
                .args(["search", "--warm", "off", "--query", "anything"])
                .output()
                .expect("run memd search"),
            "search with automatic scope off",
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("MEMD_AUTO_SCOPE=0"), "{stderr}");
        assert!(stderr.contains("--tenant-id"), "{stderr}");

        std::fs::write(project_dir.join(".memd-skip"), "").unwrap();
        let output = assert_failure(
            search(&home, &data_dir, &project_dir, "anything"),
            "search below a skip marker",
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(".memd-skip"), "{stderr}");
        assert!(!project_dir.join(".memd").exists());
    }

    #[test]
    fn failed_first_writes_leave_no_scope() {
        // 1. Failing `experience note` with missing file.
        let tmp = tempdir().unwrap();
        let (home, data_dir, project_dir) = unscoped_project(tmp.path());
        let output = command(&home, &data_dir, &project_dir)
            .args(["experience", "note", "missing-case.json"])
            .output()
            .expect("run memd experience note");
        assert_failure(output, "note with a missing file");
        assert!(!project_dir.join(".memd").exists());

        // 2. Quality gate rejection.
        let output = assert_failure(
            command(&home, &data_dir, &project_dir)
                .args([
                    "add",
                    "--warm",
                    "off",
                    "--chunk-type",
                    "summary",
                    "--tags",
                    "kind:progress",
                    "--text",
                    "starting to inspect the files",
                ])
                .output()
                .expect("run memd add"),
            "low-signal add",
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("rejected by quality gate"));
        assert!(!project_dir.join(".memd").exists());

        // 3. Store open failure (data dir is a regular file).
        let not_a_directory = tmp.path().join("data-is-a-file");
        std::fs::write(&not_a_directory, "not a store").unwrap();
        assert_failure(
            add_text(
                &home,
                &not_a_directory,
                &project_dir,
                "Validated that a failed store open leaves no scope behind.",
                &[],
            ),
            "add with an unusable data dir",
        );
        assert!(!project_dir.join(".memd").exists());
    }

    #[test]
    fn session_start_in_an_empty_project_writes_nothing_until_the_first_add() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, project_dir) = unscoped_project(tmp.path());
        let start = |label| {
            let output = command(&home, &data_dir, &project_dir)
                .args(["session-start", "--project-dir", "."])
                .output()
                .expect("run memd session-start");
            let output = assert_success(output, label);
            serde_json::from_slice::<Value>(&output.stdout).expect("session-start JSON")
        };

        let before = start("session-start before the first add");
        assert_eq!(before["skipped"], "no_stored_facts");
        assert_eq!(before["project_id"], "scoped_project");
        assert!(!project_dir.join(".memd").exists());
        assert!(!project_dir.join("memory.md").exists());

        let text = "Validated that the first add creates the scope and memory.md.";
        assert_success(add_text(&home, &data_dir, &project_dir, text, &[]), "add");
        assert_scope_created_by_first_add(&project_dir);

        let after = start("session-start after the first add");
        assert!(after.get("skipped").is_none(), "{after}");
        assert!(project_dir.join("memory.md").exists());
    }

    #[test]
    fn explicit_tenant_flags_override_scope_file() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, project_dir) = unscoped_project(tmp.path());
        write_scope(&project_dir, "alpha", "scope_project");

        let token = format!("scope_override_beta_{}", nonce());
        let text = format!("Validated explicit beta override token {token}.");
        assert_success(
            add_text(
                &home,
                &data_dir,
                &project_dir,
                &text,
                &["--tenant-id", "beta"],
            ),
            "add beta",
        );

        assert!(stats_total(&home, &data_dir, &project_dir, "beta") >= 1);
        assert_eq!(stats_total(&home, &data_dir, &project_dir, "alpha"), 0);
    }
}

mod status {
    use memd::ops::{handle_memory_add, handle_memory_search, AddParams, SearchParams};
    use memd::store::persistent::PersistentStore;
    use memd::store::Store;
    use memd::{ChunkType, MemoryChunk, ProjectId, TenantId};
    use serde_json::Value;
    use tempfile::tempdir;

    use crate::common::persistent_store;

    fn payload(response: &Value) -> Value {
        let text = response
            .get("content")
            .and_then(|c| c.get(0))
            .and_then(|i| i.get("text"))
            .and_then(Value::as_str)
            .expect("response content[0].text");
        serde_json::from_str(text).expect("result text is JSON")
    }

    async fn seed_alpha(store: &PersistentStore, tenant: &TenantId) {
        for i in 0..3 {
            store
                .add(
                    MemoryChunk::new(
                        tenant.clone(),
                        format!("decision {i}: the ingestion service uses postgres"),
                        ChunkType::Summary,
                    )
                    .with_project(ProjectId::from("alpha")),
                )
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn search_scope_status_reports_wider_hits_unknown_tenant_and_text_fallback() {
        let dir = tempdir().unwrap();
        let store = persistent_store(&dir.path().join("store")).await;
        let tenant = TenantId::new("t1").unwrap();
        seed_alpha(store.as_ref(), &tenant).await;

        // 1. Project-scoped miss reports wider_scope_hits and actionable widen_hint.
        let miss = payload(
            &handle_memory_search(
                store.as_ref(),
                SearchParams {
                    tenant_id: "t1".to_string(),
                    query: "ingestion service uses postgres".to_string(),
                    project_id: Some("beta".to_string()),
                    k: 5,
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(miss["results"].as_array().unwrap().len(), 0);
        let status = &miss["scope_status"];
        assert_eq!(status["tenant_id"], "t1");
        assert_eq!(status["project_id"], "beta");
        let wider = status["wider_scope_hits"].as_u64().unwrap();
        assert!(wider >= 1, "expected wider_scope_hits >= 1, got {wider}");
        let hint = status["widen_hint"].as_str().unwrap();
        assert!(
            !hint.contains("--project-id"),
            "widen_hint names a flag the caller may not have passed: {hint}"
        );
        assert!(
            hint.contains("tenant 't1' outside project 'beta'"),
            "widen_hint must name the tenant and the project: {hint}"
        );

        // 2. Project-scoped hit emits no widen_hint.
        let hit = payload(
            &handle_memory_search(
                store.as_ref(),
                SearchParams {
                    tenant_id: "t1".to_string(),
                    query: "ingestion service uses postgres".to_string(),
                    project_id: Some("alpha".to_string()),
                    k: 3,
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(hit["results"].as_array().unwrap().len(), 3);
        assert!(hit["scope_status"]["widen_hint"].is_null());
        assert!(hit["scope_status"]["wider_scope_hits"].is_null());

        // 3. Unknown tenant warns instead of silent empty.
        let unknown = payload(
            &handle_memory_search(
                store.as_ref(),
                SearchParams {
                    tenant_id: "t9".to_string(),
                    query: "ingestion service uses postgres".to_string(),
                    k: 5,
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );
        assert_eq!(unknown["results"].as_array().unwrap().len(), 0);
        let warnings = unknown["scope_status"]["warnings"].as_array().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.as_str().unwrap_or_default().contains("'t9'")),
            "expected a tenant-existence warning naming t9: {warnings:?}"
        );

        // 4. Dense + hybrid disabled reports text_fallback degradation in-band.
        let degraded = payload(
            &handle_memory_search(
                store.as_ref(),
                SearchParams {
                    tenant_id: "t1".to_string(),
                    query: "ingestion service uses postgres".to_string(),
                    k: 3,
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );
        let status = &degraded["scope_status"];
        assert_eq!(status["retrieval_mode"], "text_fallback");
        let warnings = status["warnings"].as_array().unwrap();
        assert!(warnings
            .iter()
            .any(|w| w.as_str().unwrap_or_default().contains("substring")));
    }

    #[tokio::test]
    async fn budget_trimmed_results_do_not_emit_false_widen_hint() {
        let dir = tempdir().unwrap();
        let store = persistent_store(&dir.path().join("store")).await;
        let tenant = TenantId::new("t1").unwrap();

        for i in 0..6 {
            store
                .add(
                    MemoryChunk::new(
                        tenant.clone(),
                        format!("alpha note {i}: the ingestion service uses postgres for durable storage and the retry queue"),
                        ChunkType::Summary,
                    )
                    .with_project(ProjectId::from("alpha")),
                )
                .await
                .unwrap();
        }
        store
            .add(
                MemoryChunk::new(
                    tenant.clone(),
                    "beta decision: the ingestion service uses postgres on the sibling project too",
                    ChunkType::Summary,
                )
                .with_project(ProjectId::from("beta")),
            )
            .await
            .unwrap();

        let parsed = payload(
            &handle_memory_search(
                store.as_ref(),
                SearchParams {
                    tenant_id: "t1".to_string(),
                    query: "ingestion service uses postgres".to_string(),
                    project_id: Some("alpha".to_string()),
                    k: 3,
                    compact: true,
                    token_budget: Some(40),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );

        let trimmed = parsed["results"].as_array().unwrap().len();
        assert!(
            trimmed < 3,
            "test precondition: token budget should trim below k, got {trimmed}"
        );
        let status = &parsed["scope_status"];
        assert!(
            status["widen_hint"].is_null(),
            "budget trimming must not trigger a widen hint: {status}"
        );
        assert!(status["wider_scope_hits"].is_null());
    }

    #[tokio::test]
    async fn first_write_to_new_tenant_is_reported() {
        let dir = tempdir().unwrap();
        let store = persistent_store(&dir.path().join("store")).await;

        let first = handle_memory_add(
            store.as_ref(),
            None,
            AddParams {
                tenant_id: "fresh_tenant".to_string(),
                text: "first durable note for a brand-new tenant".to_string(),
                chunk_type: "summary".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(payload(&first)["created_tenant"], true);

        let second = handle_memory_add(
            store.as_ref(),
            None,
            AddParams {
                tenant_id: "fresh_tenant".to_string(),
                text: "second durable note for the same tenant".to_string(),
                chunk_type: "summary".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(payload(&second).get("created_tenant").is_none());
    }
}
