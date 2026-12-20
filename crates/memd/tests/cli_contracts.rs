//! Consolidated CLI contract, surface, maintenance, doctor, memory.md,
//! counterfactual eval, report, and markdown export integration tests.

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn memd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_memd")
}

fn nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos()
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

fn run_batch(cwd: Option<&Path>, extra_args: &[&str], jsonl: &str) -> Vec<Value> {
    let mut command = Command::new(memd_bin());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let mut child = command
        .args(extra_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn memd batch");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(jsonl.as_bytes())
        .expect("write jsonl");
    let output = assert_success(
        child.wait_with_output().expect("wait for memd batch"),
        "batch",
    );
    String::from_utf8(output.stdout)
        .expect("utf8 stdout")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("jsonl row"))
        .collect()
}

fn add_summary_cmd(data_dir: &Path, warm: &str, text: &str, tags: &str) -> Command {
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

/// Kept at crate root so `current_exe()` with `--exact audit_claude_code_session_provenance`
/// resolves to this exact test path.
#[test]
fn audit_claude_code_session_provenance() {
    if std::env::var_os("MEMD_AUDIT_PROVENANCE_CHILD").is_some() {
        let context = memd::cli::capture_execution_context(Path::new("/tmp"));
        assert_eq!(context.harness.as_deref(), Some("claude"));
        assert_eq!(
            context.native_session_id.as_deref(),
            Some("claude-native-session")
        );
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "audit_claude_code_session_provenance",
            "--nocapture",
        ])
        .env("HOME", home.path())
        .env("MEMD_AUDIT_PROVENANCE_CHILD", "1")
        .env("CLAUDE_CODE_SESSION_ID", "claude-native-session")
        .env_remove("CLAUDE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("AIO_HARNESS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

mod public_surface_and_cli_contract {
    use std::path::Path;
    use std::process::Command;

    use memd::cli;
    use memd::MemoryStore;
    use serde_json::Value;

    use super::{assert_success, memd_bin, run_batch};

    fn write_project_scope(project_dir: &Path) {
        std::fs::create_dir_all(project_dir.join(".memd")).unwrap();
        std::fs::write(
            project_dir.join(".memd/project_scope.json"),
            serde_json::to_vec(&serde_json::json!({
                "tenant_id": "scoped_tenant",
                "project_id": "scoped_project",
                "interface": "cli",
                "cli_command": "memd",
                "agent_context_output": ".memd/context.md",
                "project_dir": project_dir,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn audit_cli(home: &Path) -> Command {
        let mut command = Command::new(memd_bin());
        command
            .env("HOME", home)
            .env("MEMD_AUTO_SCOPE", "1")
            .arg("--in-memory");
        command
    }

    #[test]
    fn public_cli_and_operation_paths_resolve() {
        let _ = cli::run_cli::<MemoryStore>;
        let _ = cli::run_warm_admin;
        let _ = cli::try_run_warm_client;
        let _ = cli::warm_socket_path;

        let _ = std::any::type_name::<cli::CliCommand>();
        let _ = std::any::type_name::<cli::WarmCommand>();
        let _ = std::any::type_name::<cli::WarmMode>();
        let _ = std::any::type_name::<cli::WarmProcessConfig>();
        let _ = std::any::type_name::<cli::ExportFormat>();
        let _ = std::any::type_name::<cli::CliQueryMode>();
        let _ = std::any::type_name::<cli::SearchReranker>();

        let _ = memd::ops::configure_operation_routing;
        let _ = memd::ops::handle_memory_search::<MemoryStore>;

        let _ = std::any::type_name::<memd::ops::error::McpError>();
        let _ = std::any::type_name::<memd::ops::QueryMode>();
        let _ = std::any::type_name::<memd::ops::SearchParams>();
        let _ = std::any::type_name::<memd::ops::ArtifactCreateParams>();
        let _ = std::any::type_name::<memd::ops::TaskStartParams>();
        let _ = std::any::type_name::<memd::ops::OperationError>();
        let _ = std::any::type_name::<memd::dedup::ResolvedDedup>();
        let _ = std::any::type_name::<memd::markdown_export::RenderedFile>();
    }

    #[test]
    fn eval_memory_md_never_overwrites_project_memory_md() {
        // Default writes memory-eval.md and leaves existing memory.md intact.
        let project = tempfile::tempdir().unwrap();
        let memory = project.path().join("memory.md");
        std::fs::write(&memory, "existing project memory\n").unwrap();
        let output = Command::new(memd_bin())
            .args(["--in-memory", "eval-memory-md", "--tenant-id", "eval"])
            .arg("--project-dir")
            .arg(project.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("quality thresholds failed"));
        assert_eq!(
            std::fs::read_to_string(&memory).unwrap(),
            "existing project memory\n"
        );
        assert!(project.path().join("memory-eval.md").is_file());

        // Explicit --output memory.md is rejected.
        let project = tempfile::tempdir().unwrap();
        let memory = project.path().join("memory.md");
        std::fs::write(&memory, "existing project memory\n").unwrap();
        let output = Command::new(memd_bin())
            .args(["--in-memory", "eval-memory-md", "--tenant-id", "eval"])
            .arg("--project-dir")
            .arg(project.path())
            .args(["--output", "memory.md"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("must not replace project memory.md")
        );
        assert_eq!(
            std::fs::read_to_string(&memory).unwrap(),
            "existing project memory\n"
        );

        // Symlink pointing at memory.md is also rejected.
        #[cfg(unix)]
        {
            let project = tempfile::tempdir().unwrap();
            let memory = project.path().join("memory.md");
            std::fs::write(&memory, "existing project memory\n").unwrap();
            std::os::unix::fs::symlink(&memory, project.path().join("memory-eval.md")).unwrap();
            let output = Command::new(memd_bin())
                .args(["--in-memory", "eval-memory-md", "--tenant-id", "eval"])
                .arg("--project-dir")
                .arg(project.path())
                .args(["--output", "memory-eval.md"])
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("must not replace project memory.md"));
            assert_eq!(
                std::fs::read_to_string(&memory).unwrap(),
                "existing project memory\n"
            );
        }
    }

    #[test]
    fn supported_cli_help_surfaces_resolve() {
        let commands: &[&[&str]] = &[
            &["--help"],
            &["add", "--help"],
            &["search", "--help"],
            &["agent-context", "--help"],
            &["memory-md", "--help"],
            &["eval-memory-md", "--help"],
            &["eval-retrieval", "--help"],
            &["eval-outcome-ranking", "--help"],
            &["audit", "--help"],
            &["cleanup-plan", "--help"],
            &["purge", "--help"],
            &["purge-archive", "--help"],
            &["outcome", "--help"],
            &["call", "--help"],
            &["batch", "--help"],
            &["warm", "--help"],
        ];

        for args in commands {
            let output = assert_success(
                Command::new(memd_bin())
                    .args(*args)
                    .output()
                    .expect("run memd help"),
                &format!("memd {args:?}"),
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("Usage:"),
                "missing usage in {args:?}: {stdout}"
            );
            if *args == ["--help"] {
                assert!(
                    !stdout.contains("--mode"),
                    "top-level help must not expose removed server --mode flag"
                );
            }
            assert!(
                !stdout.contains("mcp"),
                "supported help must not advertise removed MCP startup in {args:?}"
            );
        }
    }

    #[test]
    fn removed_cli_flags_and_operations_are_rejected() {
        let home = tempfile::tempdir().unwrap();
        let cases: &[(&[&str], &[&str])] = &[
            (&["--mode", "mcp"], &["--mode", "unexpected argument"]),
            (
                &["--embedding-model", "qwen3", "--in-memory", "stats"],
                &["invalid value 'qwen3'"],
            ),
            (
                &[
                    "--in-memory",
                    "call",
                    "context.search_context_documents",
                    "--json",
                    r#"{"query":"x"}"#,
                    "--warm",
                    "off",
                ],
                &["unknown tool 'context.search_context_documents'"],
            ),
            (
                &[
                    "--in-memory",
                    "call",
                    "memory.metrics",
                    "--json",
                    "{}",
                    "--warm",
                    "off",
                ],
                &["unknown"],
            ),
        ];

        for (args, expected_any) in cases {
            let output = Command::new(memd_bin())
                .env("HOME", home.path())
                .args(*args)
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "memd {args:?} unexpectedly succeeded"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                expected_any.iter().any(|needle| stderr.contains(needle)),
                "unexpected stderr for {args:?}: {stderr}"
            );
        }
    }

    #[test]
    fn batch_cli_preserves_operation_response_shapes() {
        let jsonl = r#"{"tool":"memory.add","arguments":{"tenant_id":"cli_contract","project_id":"p","text":"contract alpha memory","type":"doc","tags":["contract"]}}
{"tool":"memory.search","arguments":{"tenant_id":"cli_contract","project_id":"p","query":"contract alpha","k":1,"compact":true,"include_text":true}}
{"tool":"task.start","arguments":{"tenant_id":"cli_contract","project_id":"p","agent_id":"agent","session_id":"session","goal":"contract task"}}
{"tool":"artifact.create","arguments":{"tenant_id":"cli_contract","project_id":"p","task_id":"contract-task","artifact_kind":"evidence","summary":"contract evidence","confidence":0.9}}
not-json
"#;

        let rows = run_batch(
            None,
            &[
                "--in-memory",
                "batch",
                "--jsonl",
                "-",
                "--continue-on-error",
            ],
            jsonl,
        );

        assert_eq!(rows.len(), 5, "unexpected batch rows: {rows:#?}");
        assert_eq!(rows[0]["tool"], "memory.add");
        assert_eq!(rows[0]["ok"], true);
        assert!(rows[0]["result"]["chunk_id"].is_string());

        assert_eq!(rows[1]["tool"], "memory.search");
        assert_eq!(rows[1]["ok"], true);
        assert!(rows[1]["result"]["results"].is_array());
        assert!(rows[1]["result"]["results"][0]["chunk_id"].is_string());

        assert_eq!(rows[2]["tool"], "task.start");
        assert_eq!(rows[2]["ok"], true);
        assert!(rows[2]["result"]["task_id"].is_string());

        assert_eq!(rows[3]["tool"], "artifact.create");
        assert_eq!(rows[3]["ok"], true);
        assert!(rows[3]["result"]["artifact_id"].is_string());

        assert_eq!(rows[4]["ok"], false);
        assert!(rows[4]["error"]
            .as_str()
            .expect("error")
            .contains("invalid JSONL request"));
    }

    #[test]
    fn call_and_batch_inherit_repository_scope_and_handle_malformed_scope() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().join("project");
        let data_dir = temp.path().join("data");
        write_project_scope(&project_dir);

        // `call` inherits repo scope for structured writes.
        let added = assert_success(
            Command::new(memd_bin())
                .current_dir(&project_dir)
                .arg("--data-dir")
                .arg(&data_dir)
                .args([
                    "--search-variant",
                    "bm25-only",
                    "call",
                    "memory.add",
                    "--json",
                    r#"{"text":"scoped call memory","type":"doc"}"#,
                    "--warm",
                    "off",
                ])
                .output()
                .expect("run scoped memd call"),
            "scoped call",
        );
        let added: Value = serde_json::from_slice(&added.stdout).unwrap();
        let chunk_id = added["chunk_id"].as_str().expect("chunk id");

        let fetched = assert_success(
            Command::new(memd_bin())
                .current_dir(&project_dir)
                .arg("--data-dir")
                .arg(&data_dir)
                .args(["--search-variant", "bm25-only", "get", "--chunk-id"])
                .arg(chunk_id)
                .output()
                .expect("get scoped call write"),
            "get scoped call write",
        );
        let fetched: Value = serde_json::from_slice(&fetched.stdout).unwrap();
        assert_eq!(fetched["tenant_id"], "scoped_tenant");
        assert_eq!(fetched["project_id"], "scoped_project");

        // `batch` inherits repo scope for structured operations.
        let scoped_jsonl = r#"{"tool":"memory.add","arguments":{"text":"scoped batch memory","type":"doc"}}
{"tool":"memory.search","arguments":{"query":"scoped batch","k":1}}
"#;
        let rows = run_batch(
            Some(&project_dir),
            &["--in-memory", "batch", "--jsonl", "-", "--warm", "off"],
            scoped_jsonl,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["ok"], true);
        assert_eq!(rows[1]["ok"], true);
        assert_eq!(
            rows[1]["result"]["results"][0]["tenant_id"],
            "scoped_tenant"
        );
        assert_eq!(
            rows[1]["result"]["results"][0]["project_id"],
            "scoped_project"
        );

        // `batch --continue-on-error` keeps explicit-tenant receipts after a malformed scope error.
        let malformed_dir = temp.path().join("malformed_project");
        std::fs::create_dir_all(malformed_dir.join(".memd")).unwrap();
        std::fs::write(
            malformed_dir.join(".memd/project_scope.json"),
            "{ malformed scope",
        )
        .unwrap();
        let malformed_jsonl = r#"{"tool":"memory.add","arguments":{"tenant_id":"explicit_tenant","text":"receipt survives scope error","type":"doc"}}
{"tool":"memory.add","arguments":{"text":"must not be written","type":"doc"}}
{"tool":"memory.search","arguments":{"tenant_id":"explicit_tenant","query":"receipt survives","k":1}}
"#;
        let rows = run_batch(
            Some(&malformed_dir),
            &[
                "--in-memory",
                "batch",
                "--jsonl",
                "-",
                "--continue-on-error",
                "--warm",
                "off",
            ],
            malformed_jsonl,
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["ok"], true);
        assert_eq!(rows[1]["ok"], false);
        let scope_error = rows[1]["error"].as_str().unwrap();
        assert!(scope_error.contains("malformed"), "{scope_error}");
        assert!(
            scope_error.contains(".memd/project_scope.json"),
            "{scope_error}"
        );
        assert_eq!(rows[2]["ok"], true);
        assert_eq!(
            rows[2]["result"]["results"][0]["text"],
            "receipt survives scope error"
        );
    }

    #[test]
    fn audit_health_config_and_init_policy_regressions() {
        let home = tempfile::tempdir().unwrap();

        // memory.health reports real state without latency.
        let health = assert_success(
            audit_cli(home.path())
                .args([
                    "call",
                    "memory.health",
                    "--json",
                    r#"{"tenant_id":"audit"}"#,
                    "--warm",
                    "off",
                ])
                .output()
                .unwrap(),
            "memory.health",
        );
        let payload: Value = serde_json::from_slice(&health.stdout).unwrap();
        assert!(payload.get("latency").is_none(), "{payload}");
        for key in [
            "scope",
            "counts",
            "duplicates",
            "index_coverage",
            "payload",
            "warnings",
        ] {
            assert!(payload.get(key).is_some(), "missing {key}");
        }

        // consolidation_model config survives parsing/serialization.
        let config =
            memd::config::load_from_str("consolidation_model = 'custom-sonnet'\n").unwrap();
        let serialized = serde_json::to_value(config).unwrap();
        assert_eq!(serialized["consolidation_model"], "custom-sonnet");

        // init installs the canonical memory policy without legacy "Hard rule:".
        let project = home.path().join("project");
        std::fs::create_dir(&project).unwrap();
        assert_success(
            audit_cli(home.path())
                .args([
                    "init",
                    "--tenant-id",
                    "audit",
                    "--write-agent-files",
                    "true",
                    "--project-dir",
                ])
                .arg(&project)
                .output()
                .unwrap(),
            "init",
        );
        let policy = include_str!("../../../memd-skill/memory-policy.md").trim();
        for name in ["AGENTS.md", "CLAUDE.md", ".memd/memory_guardrails.md"] {
            let text = std::fs::read_to_string(project.join(name)).unwrap();
            assert!(
                text.contains(policy),
                "{name} differs from installer policy"
            );
            assert!(!text.contains("Hard rule:"));
        }
    }

    #[test]
    fn audit_unsafe_session_roots_do_not_create_scope() {
        let home = tempfile::tempdir().unwrap();
        let output = assert_success(
            audit_cli(home.path())
                .args(["session-start", "--project-dir"])
                .arg(home.path())
                .output()
                .unwrap(),
            "session-start home",
        );
        assert!(!home.path().join(".memd/project_scope.json").exists());
        let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(payload["skipped"], "unsafe_auto_scope_root");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let aliases = tempfile::tempdir().unwrap();
            let alias = aliases.path().join("home-alias");
            symlink(home.path(), &alias).unwrap();
            for directory in [Path::new("/"), alias.as_path()] {
                let output = assert_success(
                    audit_cli(home.path())
                        .args(["session-start", "--project-dir"])
                        .arg(directory)
                        .output()
                        .unwrap(),
                    "session-start unsafe root",
                );
                let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(payload["skipped"], "unsafe_auto_scope_root");
            }
            assert!(!home.path().join(".memd/project_scope.json").exists());
        }
    }
}

mod maintenance_and_doctor {
    use std::path::Path;
    use std::process::{Command, Output};

    use tempfile::tempdir;

    use super::{add_summary_cmd, assert_success, memd_bin, nonce};

    fn seed_orphans(warm: &Path) {
        std::fs::create_dir_all(warm).unwrap();
        for n in [42u32, 7] {
            for ext in ["hnsw.graph", "hnsw.data"] {
                std::fs::write(warm.join(format!("graph-{n}.{ext}")), b"orphan").unwrap();
            }
        }
    }

    fn run_doctor(home: &Path, strict: bool) -> Output {
        let mut command = Command::new(memd_bin());
        command.env("HOME", home).current_dir(home).arg("doctor");
        if strict {
            command.arg("--strict");
        }
        command.output().expect("run memd doctor")
    }

    #[test]
    fn maintenance_dry_run_preserves_and_aggressive_removes_orphans() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let warm = data_dir.join("tenants").join("alpha").join("warm_index");
        seed_orphans(&warm);

        let dry = assert_success(
            Command::new(memd_bin())
                .args(["maintenance"])
                .arg("--data-dir")
                .arg(&data_dir)
                .args(["--dry-run", "--aggressive"])
                .output()
                .unwrap(),
            "maintenance --dry-run",
        );
        let dry_stdout = String::from_utf8_lossy(&dry.stdout);
        assert!(
            dry_stdout.contains("would_remove_orphan_snapshots: 4"),
            "unexpected stdout:\n{dry_stdout}"
        );
        assert!(warm.join("graph-42.hnsw.graph").exists());
        assert!(warm.join("graph-7.hnsw.data").exists());

        let live = assert_success(
            Command::new(memd_bin())
                .args(["maintenance"])
                .arg("--data-dir")
                .arg(&data_dir)
                .args(["--aggressive"])
                .output()
                .unwrap(),
            "maintenance --aggressive",
        );
        let live_stdout = String::from_utf8_lossy(&live.stdout);
        assert!(
            live_stdout.contains("removed_orphan_snapshots: 4"),
            "unexpected stdout:\n{live_stdout}"
        );
        assert!(!warm.join("graph-42.hnsw.graph").exists());
        assert!(!warm.join("graph-7.hnsw.data").exists());
    }

    #[test]
    fn maintenance_tenant_filter_top_level_data_dir_and_missing_dir() {
        // Respects --tenant-id filter.
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        seed_orphans(&data_dir.join("tenants").join("alpha").join("warm_index"));
        seed_orphans(&data_dir.join("tenants").join("beta").join("warm_index"));

        assert_success(
            Command::new(memd_bin())
                .args(["maintenance"])
                .arg("--data-dir")
                .arg(&data_dir)
                .args(["--aggressive", "--tenant-id", "alpha"])
                .output()
                .unwrap(),
            "maintenance tenant filter",
        );
        assert!(!data_dir
            .join("tenants/alpha/warm_index/graph-42.hnsw.graph")
            .exists());
        assert!(data_dir
            .join("tenants/beta/warm_index/graph-42.hnsw.graph")
            .exists());

        // Inherits top-level --data-dir.
        let tmp2 = tempdir().unwrap();
        let data_dir2 = tmp2.path().join("memd_data");
        let warm2 = data_dir2.join("tenants").join("alpha").join("warm_index");
        seed_orphans(&warm2);
        let top = assert_success(
            Command::new(memd_bin())
                .args(["--data-dir"])
                .arg(&data_dir2)
                .args(["maintenance", "--aggressive"])
                .output()
                .unwrap(),
            "maintenance top-level --data-dir",
        );
        let stdout = String::from_utf8_lossy(&top.stdout);
        assert!(
            stdout.contains("removed_orphan_snapshots: 4"),
            "top-level --data-dir must be inherited; got:\n{stdout}"
        );
        assert!(!warm2.join("graph-42.hnsw.graph").exists());

        // Missing data dir is a clean no-op.
        let missing = tmp2.path().join("nonexistent");
        let noop = assert_success(
            Command::new(memd_bin())
                .args(["maintenance"])
                .arg("--data-dir")
                .arg(&missing)
                .args(["--aggressive"])
                .output()
                .unwrap(),
            "maintenance missing data dir",
        );
        let noop_stdout = String::from_utf8_lossy(&noop.stdout);
        assert!(
            noop_stdout.contains("tenants_scanned: 0"),
            "unexpected stdout:\n{noop_stdout}"
        );
    }

    #[test]
    fn doctor_strict_and_global_data_dir_and_audit_strict() {
        let home = tempdir().unwrap();
        let default_data_dir = home.path().join(".memd/data");

        assert_success(run_doctor(home.path(), false), "doctor default");
        assert!(
            !default_data_dir.exists(),
            "doctor default created {}",
            default_data_dir.display()
        );

        let strict = run_doctor(home.path(), true);
        assert_eq!(
            strict.status.code(),
            Some(2),
            "doctor --strict stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&strict.stdout),
            String::from_utf8_lossy(&strict.stderr)
        );
        let stdout = String::from_utf8_lossy(&strict.stdout);
        assert!(stdout.contains("[--]"), "{stdout}");
        assert!(stdout.contains("failing: "), "{stdout}");
        assert!(
            !default_data_dir.exists(),
            "doctor --strict created {}",
            default_data_dir.display()
        );

        // Global --data-dir flag and `audit --strict` on a healthy store.
        let custom_data = home.path().join("custom_data");
        std::fs::create_dir_all(&custom_data).unwrap();
        let token = format!("audit_strict_{}", nonce());
        let text = format!("Validation: audit strict healthy store {token} remains readable.");
        assert_success(
            add_summary_cmd(&custom_data, "off", &text, "kind:progress")
                .output()
                .expect("run memd add"),
            "seed add",
        );

        let audit = assert_success(
            Command::new(memd_bin())
                .arg("--data-dir")
                .arg(&custom_data)
                .args(["audit", "--strict", "--format", "json"])
                .output()
                .expect("run memd audit --strict"),
            "audit --strict",
        );
        let audit_stdout = String::from_utf8_lossy(&audit.stdout);
        assert!(
            audit_stdout.contains("\"unreadable_active_chunks\": 0"),
            "{audit_stdout}"
        );

        let doc = assert_success(
            Command::new(memd_bin())
                .arg("--data-dir")
                .arg(&custom_data)
                .args(["doctor", "--format", "json"])
                .env("HOME", home.path())
                .output()
                .expect("run memd doctor"),
            "doctor --data-dir",
        );
        let report: serde_json::Value =
            serde_json::from_slice(&doc.stdout).expect("doctor JSON output");
        assert_eq!(
            report["data_dir"]["path"],
            custom_data.display().to_string(),
            "doctor must diagnose the resolved --data-dir, not ~/.memd/data"
        );
        assert_eq!(report["data_dir"]["tenant_count"], 1);
        assert_eq!(report["warm_worker"]["status"], "not_running");
    }
}

#[cfg(unix)]
mod candidate_surfaces_and_memory_md_health {
    use std::path::Path;
    use std::process::{Command, Output};
    use std::time::Duration;

    use rusqlite::Connection;
    use tempfile::tempdir;

    use super::{add_summary_cmd, assert_success, memd_bin, nonce};

    fn add_bm25_summary(data_dir: &Path, text: &str) -> String {
        let output = assert_success(
            Command::new(memd_bin())
                .arg("--data-dir")
                .arg(data_dir)
                .args(["--search-variant", "bm25-only", "add", "--warm", "off"])
                .args([
                    "--tenant-id",
                    "t",
                    "--project-id",
                    "p",
                    "--chunk-type",
                    "summary",
                    "--tags",
                    "kind:decision,priority:9",
                    "--text",
                    text,
                ])
                .output()
                .unwrap(),
            "add",
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        serde_json::from_str::<serde_json::Value>(&stdout).unwrap()["chunk_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn active_chunks(data_dir: &Path) -> usize {
        let conn = Connection::open(data_dir.join("metadata.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.query_row(
            "SELECT COUNT(*)
             FROM chunks
             WHERE tenant_id = 't'
               AND status != 'deleted'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap() as usize
    }

    fn run_memory_md(data_dir: &Path, project_dir: &Path, tenant: &str, project: &str) -> Output {
        Command::new(memd_bin())
            .arg("--data-dir")
            .arg(data_dir)
            .args([
                "memory-md",
                "--tenant-id",
                tenant,
                "--project-id",
                project,
                "--project-dir",
            ])
            .arg(project_dir)
            .args(["--output", "memory.md"])
            .output()
            .expect("run memd memory-md")
    }

    fn health_bullets(content: &str) -> Vec<&str> {
        content
            .split("## Memory health\n\n")
            .nth(1)
            .unwrap_or_default()
            .lines()
            .take_while(|line| !line.is_empty())
            .collect()
    }

    #[test]
    fn candidate_text_never_reaches_agent_context_memory_md_or_report() {
        let temp = tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let project_dir = temp.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        add_bm25_summary(&data_dir, "visible surface control phoenix");
        let candidate_id = add_bm25_summary(&data_dir, "SECRET_CANDIDATE_PHOENIX_NEVER_PUBLIC");
        let connection = Connection::open(data_dir.join("metadata.db")).unwrap();
        connection
            .execute(
                "UPDATE chunks SET status = 'candidate' WHERE chunk_id = ?1",
                [&candidate_id],
            )
            .unwrap();
        drop(connection);

        let agent_context = String::from_utf8(
            assert_success(
                Command::new(memd_bin())
                    .arg("--data-dir")
                    .arg(&data_dir)
                    .args(["--search-variant", "bm25-only"])
                    .args([
                        "agent-context",
                        "--warm",
                        "off",
                        "--tenant-id",
                        "t",
                        "--project-id",
                        "p",
                        "--query",
                        "phoenix",
                        "--k",
                        "10",
                    ])
                    .output()
                    .unwrap(),
                "agent-context",
            )
            .stdout,
        )
        .unwrap();
        assert!(
            agent_context.contains("visible surface control phoenix"),
            "agent context did not return the visible control: {agent_context}"
        );
        assert!(!agent_context.contains("SECRET_CANDIDATE_PHOENIX_NEVER_PUBLIC"));

        assert_success(
            Command::new(memd_bin())
                .arg("--data-dir")
                .arg(&data_dir)
                .args(["--search-variant", "bm25-only"])
                .args([
                    "memory-md",
                    "--tenant-id",
                    "t",
                    "--project-id",
                    "p",
                    "--project-dir",
                ])
                .arg(&project_dir)
                .args(["--output", "memory.md"])
                .output()
                .unwrap(),
            "memory-md",
        );
        let memory_md = std::fs::read_to_string(project_dir.join("memory.md")).unwrap();
        assert!(!memory_md.contains("SECRET_CANDIDATE_PHOENIX_NEVER_PUBLIC"));

        let report_str = String::from_utf8(
            assert_success(
                Command::new(memd_bin())
                    .arg("--data-dir")
                    .arg(&data_dir)
                    .args(["--search-variant", "bm25-only"])
                    .args([
                        "report", "--warm", "off", "--format", "json", "--since", "24h",
                    ])
                    .current_dir(&project_dir)
                    .output()
                    .unwrap(),
                "report",
            )
            .stdout,
        )
        .unwrap();
        assert!(!report_str.contains("SECRET_CANDIDATE_PHOENIX_NEVER_PUBLIC"));
        let report: serde_json::Value = serde_json::from_str(&report_str).unwrap();
        assert_eq!(
            report.pointer("/growth/store_totals/active_chunks"),
            Some(&serde_json::json!(1))
        );
        assert_eq!(
            report.pointer("/growth/store_totals/candidate_chunks"),
            Some(&serde_json::json!(1))
        );
    }

    #[test]
    fn memory_md_health_header_counts_populated_and_fresh_stores() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let project_dir = tmp.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let unique = nonce();

        let high_a = format!(
            "Validation: memory health priority lesson alpha {unique} records durable session-start evidence with enough detail.\n\
             Agent action: Verify the memory health header counts alpha as a high-priority lesson."
        );
        let high_b = format!(
            "Decision: memory health priority lesson beta {unique} keeps explicit priority visible for future startup checks.\n\
             Agent action: Reuse beta when confirming priority-tagged chunks remain counted."
        );
        let plain = format!(
            "Validation: memory health plain lesson gamma {unique} confirms active chunk accounting without a priority tag.\n\
             Agent action: Use gamma only as a non-priority active chunk control."
        );

        assert_success(
            add_summary_cmd(&data_dir, "off", &high_a, "kind:finish,priority:9")
                .output()
                .expect("run memd add"),
            "add high_a",
        );
        assert_success(
            add_summary_cmd(&data_dir, "off", &high_b, "kind:decision,priority:9")
                .output()
                .expect("run memd add"),
            "add high_b",
        );
        assert_success(
            add_summary_cmd(&data_dir, "off", &plain, "kind:finish")
                .output()
                .expect("run memd add"),
            "add plain",
        );

        let active = active_chunks(&data_dir);
        assert_eq!(active, 3);

        assert_success(
            run_memory_md(&data_dir, &project_dir, "t", "p"),
            "memory-md populated",
        );
        let content = std::fs::read_to_string(project_dir.join("memory.md")).unwrap();
        assert_eq!(content.matches("## Memory health").count(), 1);
        assert!(
            !content.contains("## Latest Project State"),
            "memory.md must not restate repo-readable project state:\n{content}"
        );
        assert!(content.contains(&format!(
            "- facts: {active} visible in project p, {active} visible in tenant t\n"
        )));
        assert_eq!(health_bullets(&content).len(), 1, "{content}");

        // Fresh empty store renders zero-state header.
        let fresh_tmp = tempdir().unwrap();
        let fresh_data = fresh_tmp.path().join("memd_data");
        let fresh_project = fresh_tmp.path().join("project");
        std::fs::create_dir_all(&fresh_project).unwrap();
        assert_success(
            run_memory_md(&fresh_data, &fresh_project, "fresh_t", "fresh_p"),
            "memory-md fresh",
        );
        let fresh_content = std::fs::read_to_string(fresh_project.join("memory.md")).unwrap();
        assert_eq!(fresh_content.matches("## Memory health").count(), 1);
        assert!(
            !fresh_content.contains("## Latest Project State"),
            "memory.md must not restate repo-readable project state:\n{fresh_content}"
        );
        assert!(fresh_content
            .contains("- facts: 0 visible in project fresh_p, 0 visible in tenant fresh_t\n"));
        assert_eq!(health_bullets(&fresh_content).len(), 1, "{fresh_content}");
    }
}

mod memory_md_and_eval_counterfactual {
    use std::path::PathBuf;

    use memd::cli::{run_cli, CliCommand};
    use memd::config::{ProjectAliasConfig, ProjectAliasScopeConfig};
    use memd::ops::{handle_memory_add, AddParams};
    use memd::store::Store;
    use memd::{
        configure_operation_routing, ChunkType, MemoryChunk, MemoryStore, ProjectId, TenantId,
    };
    use tempfile::tempdir;

    use crate::common::persistent_store;

    static ROUTING_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn routing_guard() -> tokio::sync::MutexGuard<'static, ()> {
        ROUTING_MUTEX.lock().await
    }

    fn finish_text(task: &str) -> String {
        format!(
            "Project recurring failures bugs timeouts blockers fixes how to solve: task {task} \
             finished after resolving the blocker."
        )
    }

    async fn run_memory_md_with_global<S: Store>(
        store: &S,
        tenant: &str,
        project: &str,
        global_limit: usize,
    ) -> String {
        let dir = tempdir().unwrap();
        run_cli(
            store,
            None,
            CliCommand::MemoryMd {
                tenant_id: Some(tenant.to_string()),
                project_id: Some(project.to_string()),
                project_dir: dir.path().to_path_buf(),
                output: PathBuf::from("memory.md"),
                project_limit: 10,
                global_limit,
                lesson_limit: 3,
                candidate_k: 40,
                explain_output: None,
            },
        )
        .await
        .unwrap();
        std::fs::read_to_string(dir.path().join("memory.md")).unwrap()
    }

    async fn run_memory_md<S: Store>(store: &S, tenant: &str, project: &str) -> String {
        run_memory_md_with_global(store, tenant, project, 0).await
    }

    #[tokio::test]
    async fn generated_highlight_library_is_hidden_while_priority_and_source_finishes_rank() {
        let store = MemoryStore::new();
        let tenant = TenantId::new("phase1_tenant").unwrap();
        let project = "phase1_project";

        // T1 carries explicit priority:9; T2..T5 are unprioritized source finishes.
        store
            .add(
                MemoryChunk::new(
                    tenant.clone(),
                    format!(
                        "{} Operator flagged this lesson as a high-priority keeper.",
                        finish_text("T1")
                    ),
                    ChunkType::Summary,
                )
                .with_project(ProjectId::from(project))
                .with_tags(vec![
                    "kind:finish".to_string(),
                    "task:kind:task_finish".to_string(),
                    "task:id:T1".to_string(),
                    "priority:9".to_string(),
                ]),
            )
            .await
            .unwrap();

        for i in 2..=5 {
            let task_id = format!("T{i}");
            store
                .add(
                    MemoryChunk::new(
                        tenant.clone(),
                        format!(
                            "{} Routine maintenance, low importance.",
                            finish_text(&task_id)
                        ),
                        ChunkType::Summary,
                    )
                    .with_project(ProjectId::from(project))
                    .with_tags(vec![
                        "kind:finish".to_string(),
                        "task:kind:task_finish".to_string(),
                        format!("task:id:{task_id}"),
                    ]),
                )
                .await
                .unwrap();
        }

        let summary = "Highlight library for phase1_project contains 5 ranked lessons with \
             future-agent uplift.\nCovers tasks: task:id:T1, task:id:T2, task:id:T3, task:id:T4, task:id:T5";
        store
            .add(
                MemoryChunk::new(tenant.clone(), summary, ChunkType::Summary)
                    .with_project(ProjectId::from(project))
                    .with_tags(vec![
                        "task:role:highlight_library".to_string(),
                        "task:status:generated".to_string(),
                        "kind:finish".to_string(),
                    ]),
            )
            .await
            .unwrap();

        let content = run_memory_md(&store, "phase1_tenant", project).await;
        assert!(
            !content.contains("Highlight library for phase1_project"),
            "generated digest wrapper must be hidden from memory.md\n---\n{content}"
        );
        assert!(
            content.contains("Operator flagged this lesson as a high-priority keeper"),
            "priority:9 finish must still rank:\n{content}"
        );
        assert!(
            content.contains("Routine maintenance, low importance"),
            "covered source finishes should remain eligible when their generated digest is hidden:\n{content}"
        );
    }

    #[tokio::test]
    async fn project_alias_allows_memory_md_to_use_hyphenated_bester_scope() {
        let _guard = routing_guard().await;
        configure_operation_routing(false, Vec::new());

        let store = MemoryStore::new();
        let tenant = TenantId::new("phase1_alias_tenant").unwrap();
        store
            .add(
                MemoryChunk::new(
                    tenant.clone(),
                    "Project recurring failures bugs timeouts blockers fixes how to solve: \
                     Bester Tailscale gateway restore lesson came from the hyphenated project.",
                    ChunkType::Summary,
                )
                .with_project(ProjectId::from("bester-hosting"))
                .with_tags(vec!["kind:finish".to_string(), "priority:9".to_string()]),
            )
            .await
            .unwrap();

        let isolated = run_memory_md(&store, "phase1_alias_tenant", "bester_hosting").await;
        assert!(
            !isolated.contains("Bester Tailscale gateway restore lesson"),
            "underscore scope must not silently merge hyphenated memories without an explicit alias"
        );

        configure_operation_routing(
            false,
            vec![ProjectAliasConfig {
                tenant_id: "phase1_alias_tenant".to_string(),
                project_id: "bester_hosting".to_string(),
                aliases: vec![ProjectAliasScopeConfig {
                    tenant_id: "phase1_alias_tenant".to_string(),
                    project_id: Some("bester-hosting".to_string()),
                    reason: Some("project_id_separator_drift".to_string()),
                }],
            }],
        );

        let aliased = run_memory_md(&store, "phase1_alias_tenant", "bester_hosting").await;
        configure_operation_routing(false, Vec::new());

        assert!(
            aliased.contains("Bester Tailscale gateway restore lesson"),
            "explicit alias should let pinned underscore scope retrieve useful hyphenated memories:\n{aliased}"
        );
    }

    #[tokio::test]
    async fn ephemeral_progress_is_hidden_from_default_memory_md() {
        let dir = tempdir().unwrap();
        let store = persistent_store(dir.path()).await;
        let tenant = TenantId::new("phase2_ephemeral_memory_md").unwrap();
        let project = "phase2_project";

        store
            .add(
                MemoryChunk::new(
                    tenant.clone(),
                    "Project recurring failures bugs timeouts blockers fixes how to solve: \
                     durable validation lesson remains visible in memory.md.",
                    ChunkType::Summary,
                )
                .with_project(ProjectId::from(project))
                .with_tags(vec!["kind:finish".to_string(), "priority:9".to_string()]),
            )
            .await
            .unwrap();

        handle_memory_add(
            store.as_ref(),
            None,
            AddParams {
                tenant_id: tenant.to_string(),
                project_id: Some(project.to_string()),
                text: "starting to inspect the files for project recurring failures bugs timeouts \
                       blockers fixes how to solve"
                    .to_string(),
                chunk_type: "summary".to_string(),
                tags: vec!["kind:progress".to_string()],
                mode: Some("conversation".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let content = run_memory_md(store.as_ref(), "phase2_ephemeral_memory_md", project).await;
        assert!(
            content.contains("durable validation lesson remains visible"),
            "durable lesson should still appear in memory.md:\n{content}"
        );
        assert!(
            !content.contains("starting to inspect the files"),
            "ephemeral progress should be hidden from default memory.md:\n{content}"
        );
    }

    #[tokio::test]
    async fn project_and_machine_candidates_are_deduplicated_after_union_assignment() {
        let store = MemoryStore::new();
        let tenant = TenantId::new("phase2_union_memory_md").unwrap();
        let active_project = "active-project";
        let active_text = "Project architecture key decisions tradeoffs: all projects must keep cache keys tenant scoped. Agent action: verify tenant scope before reuse.";
        store
            .add(
                MemoryChunk::new(tenant.clone(), active_text, ChunkType::Decision)
                    .with_project(ProjectId::from(active_project))
                    .with_tags(vec![
                        "kind:decision".to_string(),
                        "topic:tenant-cache-scope".to_string(),
                        "priority:9".to_string(),
                    ]),
            )
            .await
            .unwrap();
        store
            .add(
                MemoryChunk::new(
                    tenant.clone(),
                    "Machine-wide cache guidance for all projects. Agent action: reuse the scoped-cache rule only after verification.",
                    ChunkType::Summary,
                )
                .with_project(ProjectId::from("other-project"))
                .with_tags(vec![
                    "kind:decision".to_string(),
                    "topic:tenant-cache-scope".to_string(),
                    "priority:8".to_string(),
                    "global".to_string(),
                ]),
            )
            .await
            .unwrap();
        // Negative prose mentioning machine-wide/all projects/global default without
        // explicit share tags must never leak from another project into target memory.md.
        for leaked_text in [
            "ONLY-COPPER keep calibration overrides local and do not change the machine-wide default.",
            "LIMITED-COBALT prototype is private to this project; do not apply it to all projects.",
            "PRIVATE-NICKEL use a local fixture instead of the global default.",
        ] {
            store
                .add(
                    MemoryChunk::new(tenant.clone(), leaked_text, ChunkType::Decision)
                        .with_project(ProjectId::from("other-project"))
                        .with_tags(vec!["kind:decision".to_string(), "priority:5".to_string()]),
                )
                .await
                .unwrap();
        }

        let content =
            run_memory_md_with_global(&store, "phase2_union_memory_md", active_project, 10).await;

        assert_eq!(content.matches(active_text).count(), 1, "{content}");
        assert!(content.contains("## Project Fact Library"), "{content}");
        assert!(
            !content.contains("Machine-wide cache guidance for all projects"),
            "cross-section topic duplicate should yield to the active project item:\n{content}"
        );
        for marker in ["ONLY-COPPER", "LIMITED-COBALT", "PRIVATE-NICKEL"] {
            assert!(
                !content.contains(marker),
                "negative-prose project fact {marker} must not leak into machine-wide memory.md:\n{content}"
            );
        }
    }

    #[tokio::test]
    async fn eval_counterfactual_reports_sane_deltas() {
        let dir = tempdir().unwrap();
        let store = persistent_store(&dir.path().join("store")).await;
        let tenant = TenantId::new("t").unwrap();
        let project = "p";

        for i in 0..5 {
            store
                .add(
                    MemoryChunk::new(
                        tenant.clone(),
                        format!("raw chunk {i}: tenant scoped cache keys hit the bug"),
                        ChunkType::Summary,
                    )
                    .with_project(ProjectId::from(project))
                    .with_tags(vec!["kind:finish".to_string()]),
                )
                .await
                .unwrap();
        }
        store
            .add(
                MemoryChunk::new(
                    tenant.clone(),
                    "Consolidated lesson: tenant scoped cache keys are the durable fix.",
                    ChunkType::Summary,
                )
                .with_project(ProjectId::from(project))
                .with_tags(vec![
                    "kind:consolidated".to_string(),
                    "priority:8".to_string(),
                ]),
            )
            .await
            .unwrap();

        let qpath = dir.path().join("queries.jsonl");
        std::fs::write(
            &qpath,
            "{\"query\":\"tenant scoped cache keys\",\"label\":\"q1\"}\n",
        )
        .unwrap();

        run_cli(
            store.as_ref(),
            None,
            CliCommand::EvalCounterfactual {
                tenant_id: "t".to_string(),
                project_id: Some(project.to_string()),
                project_dir: dir.path().to_path_buf(),
                queries: Some(qpath),
                k: 5,
            },
        )
        .await
        .expect("eval-counterfactual run");

        let reports_dir = dir.path().join("evals/bench/reports");
        let entries: Vec<_> = std::fs::read_dir(&reports_dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "expected one report file");
        let report = std::fs::read_to_string(entries[0].as_ref().unwrap().path()).unwrap();
        assert!(report.contains("# Counterfactual Retrieval Eval"));
        assert!(report.contains("| 1 | q1 |"));
        assert!(report.contains("overlap@k"));
    }
}

#[cfg(unix)]
mod report_cli {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::time::{Duration, Instant};

    use memd::store::persistent::{PersistentStore, PersistentStoreConfig};
    use memd::store::Store;
    use memd::types::{ChunkType, MemoryChunk, ProjectId, TenantId};
    use serde_json::Value;
    use tempfile::tempdir;

    use super::{add_summary_cmd, assert_success, memd_bin, nonce};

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

    fn warm_pid_files(data_dir: &Path) -> Vec<PathBuf> {
        let warm_dir = data_dir.join("warm");
        let Ok(entries) = std::fs::read_dir(warm_dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path().join("memd.pid"))
            .filter(|path| path.is_file())
            .collect()
    }

    fn warm_pids(data_dir: &Path) -> Vec<u32> {
        warm_pid_files(data_dir)
            .into_iter()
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

    fn parse_worker_pid(stdout: &[u8], data_dir: &Path) -> u32 {
        let value: Value = serde_json::from_slice(stdout).expect("warm start JSON");
        value
            .get("pid")
            .and_then(Value::as_u64)
            .or_else(|| value.pointer("/result/pid").and_then(Value::as_u64))
            .and_then(|pid| u32::try_from(pid).ok())
            .or_else(|| warm_pids(data_dir).into_iter().next())
            .expect("worker pid")
    }

    fn start_worker(data_dir: &Path) -> (WorkerGuard, u32) {
        let output = assert_success(
            Command::new(memd_bin())
                .arg("--data-dir")
                .arg(data_dir)
                .args(["warm", "start"])
                .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "10000")
                .output()
                .expect("run memd warm start"),
            "warm start",
        );
        let pid = parse_worker_pid(&output.stdout, data_dir);
        assert!(pid_is_running(pid), "worker pid {pid} is not running");
        (
            WorkerGuard {
                data_dir: data_dir.to_path_buf(),
            },
            pid,
        )
    }

    fn stop_worker(data_dir: &Path) {
        assert_success(
            Command::new(memd_bin())
                .arg("--data-dir")
                .arg(data_dir)
                .args(["warm", "stop"])
                .output()
                .expect("run memd warm stop"),
            "warm stop",
        );
    }

    fn search_success(data_dir: &Path, warm: &str, query: &str) {
        assert_success(
            Command::new(memd_bin())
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
                .arg(query)
                .output()
                .expect("run memd search"),
            "search",
        );
    }

    fn agent_context_command(data_dir: &Path, warm: &str, query: &str) -> Command {
        let mut command = Command::new(memd_bin());
        command
            .arg("--data-dir")
            .arg(data_dir)
            .args([
                "agent-context",
                "--warm",
                warm,
                "--tenant-id",
                "t",
                "--project-id",
                "p",
                "--query",
            ])
            .arg(query)
            .args(["--k", "2"]);
        command
    }

    fn report_command(data_dir: &Path, warm: &str, format: &str, since: &str) -> Command {
        let mut command = Command::new(memd_bin());
        command.arg("--data-dir").arg(data_dir).args([
            "report", "--warm", warm, "--format", format, "--since", since,
        ]);
        if let Some(parent) = data_dir.parent() {
            command.current_dir(parent);
        }
        command
    }

    fn add_success(data_dir: &Path, warm: &str, text: &str, tags: &str) -> Value {
        let output = assert_success(
            add_summary_cmd(data_dir, warm, text, tags)
                .output()
                .expect("run memd add"),
            "add",
        );
        serde_json::from_slice(&output.stdout).expect("add JSON")
    }

    fn report_json(data_dir: &Path, warm: &str, strict: bool) -> Output {
        let mut command = report_command(data_dir, warm, "json", "24h");
        if strict {
            command.arg("--strict");
        }
        command.output().expect("run memd report")
    }

    fn has_warn_line(report: &Value, name: &str) -> bool {
        report
            .pointer("/self_diagnosis/lines")
            .and_then(Value::as_array)
            .is_some_and(|lines| {
                lines.iter().any(|line| {
                    line.get("level").and_then(Value::as_str) == Some("warn")
                        && line.get("name").and_then(Value::as_str) == Some(name)
                })
            })
    }

    #[test]
    fn end_to_end_json_matches_seeded_ground_truth() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, _pid) = start_worker(&data_dir);
        let unique = nonce();
        let search_token = format!("report_hit_token_{unique}");
        let miss_token = format!("report_miss_token_{unique}");
        search_success(&data_dir, "required", &miss_token);

        let priority_text = format!(
            "Validation: priority report digest entry {search_token} records a concrete outcome.\nAgent action: Verify report JSON includes this priority digest entry."
        );
        let priority = add_success(
            &data_dir,
            "required",
            &priority_text,
            "kind:decision,priority:9",
        );
        let priority_chunk_id = priority
            .get("chunk_id")
            .and_then(Value::as_str)
            .expect("priority chunk id")
            .to_string();

        let progress_text = format!(
            "Validation: report ledger progress chunk {unique} confirms admitted add accounting."
        );
        add_success(&data_dir, "required", &progress_text, "kind:progress");

        let consolidated_text = format!(
            "Validation: consolidated report lesson {unique} is available.\nAgent action: Reuse the consolidated report lesson when checking diagnostics."
        );
        add_success(
            &data_dir,
            "required",
            &consolidated_text,
            "kind:consolidated",
        );

        let rejected_text = format!("starting to look at things {unique}");
        let rejected = add_summary_cmd(&data_dir, "required", &rejected_text, "kind:progress")
            .output()
            .expect("run rejected add");
        assert!(
            !rejected.status.success(),
            "rejected add unexpectedly succeeded: stdout:\n{}",
            String::from_utf8_lossy(&rejected.stdout)
        );

        search_success(&data_dir, "required", &search_token);
        search_success(&data_dir, "required", &format!("{search_token} priority"));
        assert_success(
            agent_context_command(&data_dir, "required", &search_token)
                .output()
                .expect("run memd agent-context"),
            "agent-context",
        );

        let output = assert_success(report_json(&data_dir, "required", false), "report");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let value: Value = serde_json::from_slice(&output.stdout).expect("report JSON");

        assert_eq!(
            value
                .pointer("/growth/adds/admitted")
                .and_then(Value::as_u64),
            Some(3)
        );
        assert_eq!(
            value
                .pointer("/growth/adds/rejected/total")
                .and_then(Value::as_u64),
            Some(1)
        );
        let rejected_by_reason = value
            .pointer("/growth/adds/rejected/by_reason")
            .and_then(Value::as_object)
            .expect("rejected by_reason object");
        assert_eq!(rejected_by_reason.len(), 1, "{rejected_by_reason:?}");
        let (reason, count) = rejected_by_reason.iter().next().unwrap();
        assert!(reason.contains("low-signal"), "{reason}");
        assert_eq!(count.as_u64(), Some(1));
        assert_eq!(
            value
                .pointer("/growth/adds/downgraded")
                .and_then(Value::as_u64),
            Some(0)
        );
        assert_eq!(
            value
                .pointer("/retrieval_usefulness/searches")
                .and_then(Value::as_u64),
            Some(3)
        );
        assert_eq!(
            value
                .pointer("/retrieval_usefulness/zero_hits")
                .and_then(Value::as_u64),
            Some(1)
        );
        assert_eq!(
            value
                .pointer("/retrieval_usefulness/agent_context_calls")
                .and_then(Value::as_u64),
            Some(1)
        );
        assert_eq!(
            value
                .pointer("/retrieval_usefulness/distinct_queries")
                .and_then(Value::as_u64),
            Some(3)
        );
        assert_eq!(
            value
                .pointer("/growth/store_totals/active_chunks")
                .and_then(Value::as_u64),
            Some(3)
        );
        assert_eq!(
            value
                .pointer("/learning_digest/consolidated_in_window")
                .and_then(Value::as_u64),
            Some(1)
        );
        let digest_entries = value
            .pointer("/learning_digest/entries")
            .and_then(Value::as_array)
            .expect("digest entries");
        let priority_entry = digest_entries
            .iter()
            .find(|entry| {
                entry
                    .get("chunk_id")
                    .and_then(Value::as_str)
                    .is_some_and(|chunk_id| chunk_id == priority_chunk_id)
            })
            .expect("priority digest entry");
        assert_eq!(
            priority_entry.get("agent_action").and_then(Value::as_str),
            Some("Verify report JSON includes this priority digest entry")
        );
        assert!(
            value
                .pointer("/self_diagnosis/warn_count")
                .and_then(Value::as_u64)
                .is_some(),
            "warn_count missing"
        );
        assert!(
            !value["retrieval_usefulness"]
                .to_string()
                .contains(&search_token),
            "raw query token leaked into retrieval section: {stdout}"
        );

        stop_worker(&data_dir);
        drop(guard);
    }

    #[test]
    fn markdown_sections_and_since_parsing() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let text = format!(
            "Validation: markdown report smoke {} confirms section rendering.",
            nonce()
        );
        add_success(&data_dir, "off", &text, "kind:progress");

        let output = assert_success(
            report_command(&data_dir, "off", "markdown", "24h")
                .output()
                .expect("run markdown report"),
            "markdown report",
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for header in [
            "## Growth",
            "## Learning digest",
            "## Retrieval usefulness",
            "## Self-diagnosis",
        ] {
            assert!(stdout.contains(header), "missing {header}:\n{stdout}");
        }
        assert!(
            stdout.contains("- [ok]") || stdout.contains("- [warn]"),
            "missing diagnosis status:\n{stdout}"
        );
        assert!(
            stdout.contains("- per_chunk_serve_counts:"),
            "missing per-chunk serve counts line:\n{stdout}"
        );
        assert!(
            stdout.contains("- high_priority_in_window: `"),
            "missing high-priority learning digest line:\n{stdout}"
        );

        for value in ["banana", "0d", "7w"] {
            let output = report_command(&data_dir, "off", "markdown", value)
                .output()
                .expect("run invalid report");
            assert!(!output.status.success(), "{value} unexpectedly succeeded");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("invalid --since"), "{stderr}");
            assert!(stderr.contains("<N>d"), "{stderr}");
            assert!(stderr.contains("<N>h"), "{stderr}");
        }

        assert_success(
            report_command(&data_dir, "off", "markdown", "3d")
                .output()
                .expect("run valid 3d report"),
            "report --since 3d",
        );
    }

    #[test]
    fn strict_exit_codes() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (_guard, _pid) = start_worker(&data_dir);
        let unique = nonce();
        for i in 0..21 {
            search_success(
                &data_dir,
                "required",
                &format!("strict_zero_hit_{unique}_{i}"),
            );
        }

        let strict = report_json(&data_dir, "required", true);
        assert_eq!(
            strict.status.code(),
            Some(2),
            "strict stdout:\n{}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let non_strict = assert_success(report_json(&data_dir, "required", false), "non-strict");
        let strict_value: Value =
            serde_json::from_slice(&strict.stdout).expect("strict report JSON");
        let non_strict_value: Value =
            serde_json::from_slice(&non_strict.stdout).expect("non-strict report JSON");
        assert!(
            has_warn_line(&strict_value, "zero_hit_share"),
            "{}",
            String::from_utf8_lossy(&strict.stdout)
        );
        assert!(
            has_warn_line(&non_strict_value, "zero_hit_share"),
            "{}",
            String::from_utf8_lossy(&non_strict.stdout)
        );

        let direct = report_json(&data_dir, "off", true);
        assert_eq!(direct.status.code(), Some(2));

        let healthy_tmp = tempdir().unwrap();
        let healthy_data = healthy_tmp.path().join("memd_data");
        let (_healthy_guard, _pid) = start_worker(&healthy_data);
        let token = format!("strict_healthy_hit_{}", nonce());
        let text = format!("Validation: strict healthy chunk {token} is searchable.");
        add_success(&healthy_data, "required", &text, "kind:progress");
        search_success(&healthy_data, "required", &token);
        assert_success(
            report_json(&healthy_data, "required", true),
            "healthy strict",
        );
    }

    #[tokio::test]
    async fn perf_10k_chunk_store_under_bound() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let config = PersistentStoreConfig {
            data_dir: data_dir.clone(),
            enable_dense_search: false,
            enable_hybrid_search: false,
            ..Default::default()
        };
        let store = PersistentStore::open(config).unwrap();
        let tenant = TenantId::new("t").unwrap();
        let project = ProjectId::from("p");
        let unique = nonce();

        for batch_start in (0..10_000).step_by(500) {
            let mut batch = Vec::with_capacity(500);
            for i in batch_start..batch_start + 500 {
                let text = format!(
                    "Validation: perf report chunk {unique} #{i} records deterministic synthetic content.\nAgent action: Verify perf report chunk {i} remains readable."
                );
                let mut chunk = MemoryChunk::new(tenant.clone(), text, ChunkType::Summary)
                    .with_project(project.clone());
                if i < 250 {
                    chunk = chunk.with_tags(vec![
                        "kind:consolidated".to_string(),
                        "priority:9".to_string(),
                    ]);
                } else {
                    chunk = chunk.with_tags(vec!["kind:progress".to_string()]);
                }
                batch.push(chunk);
            }
            store.add_batch(batch).await.unwrap();
        }
        drop(store);

        let start = Instant::now();
        let output = assert_success(
            report_command(&data_dir, "off", "json", "30d")
                .output()
                .expect("run perf report"),
            "perf report",
        );
        let elapsed = start.elapsed();
        println!("report perf 10k chunks: {} ms", elapsed.as_millis());
        assert!(elapsed < Duration::from_secs(10), "elapsed={elapsed:?}");
        let value: Value = serde_json::from_slice(&output.stdout).expect("report JSON");
        assert_eq!(
            value
                .pointer("/growth/store_totals/active_chunks")
                .and_then(Value::as_u64),
            Some(10_000)
        );
    }

    #[test]
    fn report_surfaces_per_chunk_serve_counts_from_central_log() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let unique = nonce();
        let token = format!("serve_count_token_{unique}");
        let (_worker, _pid) = start_worker(&data_dir);

        let text = format!(
            "Validation: serve-count chunk {token} records a concrete retrievable outcome.\nAgent action: retrieve this chunk so it appears in serve counts."
        );
        add_success(&data_dir, "required", &text, "kind:decision,priority:7");

        assert_success(
            agent_context_command(&data_dir, "required", &token)
                .output()
                .expect("run memd agent-context"),
            "agent-context",
        );

        let output = assert_success(report_json(&data_dir, "off", false), "report");
        let value: Value = serde_json::from_slice(&output.stdout).expect("report JSON");

        let distinct = value
            .pointer("/retrieval_usefulness/distinct_served_chunks")
            .and_then(Value::as_u64)
            .expect("distinct_served_chunks present");
        assert!(
            distinct >= 1,
            "central hit log should yield at least one served chunk, got {distinct}"
        );
        let total = value
            .pointer("/retrieval_usefulness/total_serves")
            .and_then(Value::as_u64)
            .expect("total_serves present");
        assert!(total >= 1, "total_serves should be >= 1, got {total}");
        let top = value
            .pointer("/retrieval_usefulness/top_served_chunks")
            .and_then(Value::as_array)
            .expect("top_served_chunks array");
        assert!(
            !top.is_empty(),
            "top_served_chunks must list at least one chunk"
        );
        assert!(
            top[0].get("chunk_id").and_then(Value::as_str).is_some(),
            "served chunk entries must carry a chunk_id"
        );
        let summary = value
            .pointer("/retrieval_usefulness/per_chunk_serve_counts")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            summary.contains("distinct_chunks="),
            "summary should report real counts, got: {summary}"
        );

        // Cold run opens store read-only and appends no hit line.
        stop_worker(&data_dir);
        assert_success(
            agent_context_command(&data_dir, "off", &token)
                .output()
                .expect("run cold memd agent-context"),
            "cold agent-context",
        );
        let output = assert_success(
            report_json(&data_dir, "off", false),
            "report after cold run",
        );
        let after: Value = serde_json::from_slice(&output.stdout).expect("report JSON");
        assert_eq!(
            after
                .pointer("/retrieval_usefulness/total_serves")
                .and_then(Value::as_u64),
            Some(total),
            "a read-only run must not log serves"
        );
    }
}

mod markdown_export {
    use crate::common::*;

    #[tokio::test]
    async fn export_markdown_renders_frontmatter_groups_filters_and_handles_empty() {
        let (server, _tmp) = test_server().await;

        // Empty tenant returns empty files array.
        let empty = call_tool(
            &server,
            "memory.export_markdown",
            serde_json::json!({ "tenant_id": "empty_tenant" }),
        )
        .await;
        assert!(
            parse_result_text(&empty)["files"]
                .as_array()
                .expect("files array")
                .is_empty(),
            "empty tenant should return empty files array"
        );

        // Populate p1 (doc + code) and p2 (doc).
        for (project, chunk_type, text) in [
            ("p1", "doc", "First note about the freeze."),
            ("p1", "code", "fn main() {}"),
            ("p2", "doc", "Second note about the migration."),
        ] {
            call_tool(
                &server,
                "memory.add",
                serde_json::json!({
                    "tenant_id": "t",
                    "project_id": project,
                    "text": text,
                    "type": chunk_type,
                }),
            )
            .await;
        }

        let r = call_tool(
            &server,
            "memory.export_markdown",
            serde_json::json!({ "tenant_id": "t" }),
        )
        .await;
        let files = parse_result_text(&r)["files"]
            .as_array()
            .expect("files array")
            .clone();
        assert_eq!(
            files.len(),
            3,
            "expected one file per (project, type) bucket"
        );
        let paths: Vec<&str> = files
            .iter()
            .map(|f| {
                let content = f["content"].as_str().expect("content string");
                assert!(!content.is_empty());
                assert!(
                    content.contains("---"),
                    "rendered markdown should carry YAML frontmatter delimited by ---"
                );
                f["path"].as_str().expect("file.path")
            })
            .collect();
        assert!(paths.iter().any(|p| p.contains("p1/doc")), "{paths:?}");
        assert!(paths.iter().any(|p| p.contains("p1/code")), "{paths:?}");
        assert!(paths.iter().any(|p| p.contains("p2/doc")), "{paths:?}");

        // Filter by project_id returns only that project's buckets.
        let filtered = call_tool(
            &server,
            "memory.export_markdown",
            serde_json::json!({ "tenant_id": "t", "project_id": "p1" }),
        )
        .await;
        let filtered_paths: Vec<String> = parse_result_text(&filtered)["files"]
            .as_array()
            .expect("files array")
            .iter()
            .map(|f| f["path"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(filtered_paths.len(), 2, "{filtered_paths:?}");
        assert!(filtered_paths.iter().all(|p| p.contains("p1/")));
    }

    #[tokio::test]
    async fn export_markdown_keeps_collision_prone_project_ids_distinct() {
        let (server, _tmp) = test_server().await;
        for (project, text) in [("a.b", "from a.b"), ("a_b", "from a_b")] {
            call_tool(
                &server,
                "memory.add",
                serde_json::json!({
                    "tenant_id": "t",
                    "project_id": project,
                    "text": text,
                    "type": "doc",
                }),
            )
            .await;
        }

        let r = call_tool(
            &server,
            "memory.export_markdown",
            serde_json::json!({ "tenant_id": "t" }),
        )
        .await;
        let files = parse_result_text(&r)["files"]
            .as_array()
            .expect("files array")
            .clone();
        assert_eq!(
            files.len(),
            2,
            "collision-prone projects 'a.b' and 'a_b' must produce two files"
        );
        let paths: Vec<&str> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert_ne!(paths[0], paths[1], "paths must differ — got {paths:?}");
        let contents: Vec<&str> = files
            .iter()
            .map(|f| f["content"].as_str().unwrap())
            .collect();
        assert!(contents.iter().any(|c| c.contains("project: a.b")));
        assert!(contents.iter().any(|c| c.contains("project: a_b")));
    }
}
