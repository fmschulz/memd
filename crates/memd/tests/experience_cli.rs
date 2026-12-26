#![cfg(unix)]

use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const TENANT: &str = "experience_cli_tenant";
const PROJECT: &str = "experience_cli_project";
const PROJECT_A: &str = "note_project_a";
const PROJECT_B: &str = "note_project_b";
const THREAD_ORIGIN: &str = "codex-thread-origin";
const THREAD_REPAIR: &str = "codex-thread-repair";
const FULL_KINDS: [&str; 5] = ["problem", "attempt", "attempt", "observed_check", "lesson"];

type CaseEdit = fn(&mut Value);

fn memd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_memd")
}

struct WorkerGuard {
    data_dir: PathBuf,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let _ = Command::new(memd_bin())
            .arg("--data-dir")
            .arg(&self.data_dir)
            .args(["--search-variant", "bm25-only", "warm", "stop"])
            .output();
        for pid in warm_pids(&self.data_dir) {
            if Path::new("/proc").join(pid.to_string()).exists() {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
        }
    }
}

struct CliEnv {
    temp: TempDir,
    project_dir: PathBuf,
    data_dir: PathBuf,
}

impl CliEnv {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().join("project");
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&project_dir).unwrap();
        Self {
            temp,
            project_dir,
            data_dir,
        }
    }

    fn with_scope() -> Self {
        let env = Self::new();
        write_project_scope(&env.project_dir);
        env
    }

    fn write_case(&self, name: &str, case: &Value) -> PathBuf {
        write_case(self.temp.path(), name, case)
    }

    fn note(&self, project: &str, file: &Path, extra: &[&str]) -> Value {
        note_case(&self.data_dir, &self.project_dir, project, file, extra)
    }

    fn evolve(&self, project: &str, id: &str, case: &Value) -> Value {
        let file = self.write_case("replacement.json", case);
        let command = self.experience(project, &["evolve", id, file.to_str().unwrap()]);
        successful_json(command, "experience evolve").0
    }

    fn find(&self, project: &str, query: &str, extra: &[&str]) -> Value {
        find_in(&self.data_dir, &self.project_dir, project, query, extra)
    }

    fn get(&self, project: &str, problem_id: &str) -> Command {
        get_in(&self.data_dir, &self.project_dir, project, problem_id)
    }

    fn experience(&self, project: &str, args: &[&str]) -> Command {
        experience_in(&self.data_dir, &self.project_dir, project, args)
    }
}

fn warm_pids(data_dir: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(data_dir.join("warm")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("memd.pid")).ok())
        .filter_map(|text| text.lines().next()?.trim().parse().ok())
        .collect()
}

fn write_project_scope(project_dir: &Path) {
    std::fs::create_dir_all(project_dir.join(".memd")).unwrap();
    std::fs::write(
        project_dir.join(".memd/project_scope.json"),
        serde_json::to_vec(&json!({
            "tenant_id": TENANT,
            "project_id": PROJECT,
            "interface": "cli",
            "cli_command": "memd",
            "agent_context_output": ".memd/context.md",
            "project_dir": project_dir,
        }))
        .unwrap(),
    )
    .unwrap();
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
}

fn base_command(data_dir: &Path, project_dir: &Path) -> Command {
    let mut command = Command::new(memd_bin());
    command
        .current_dir(project_dir)
        .arg("--data-dir")
        .arg(data_dir)
        .args(["--search-variant", "bm25-only"]);
    command
}

fn client_command(data_dir: &Path, project_dir: &Path, thread_id: &str) -> Command {
    let mut command = base_command(data_dir, project_dir);
    command
        .env("AIO_HARNESS", "codex")
        .env("AIO_MODEL", "simulation-model")
        .env("CODEX_SESSION_ID", format!("session-{thread_id}"))
        .env("CODEX_THREAD_ID", thread_id);
    command
}

fn experience_command(data_dir: &Path, project_dir: &Path, thread_id: &str, warm: &str) -> Command {
    let mut command = client_command(data_dir, project_dir, thread_id);
    command.args([
        "experience",
        "--tenant-id",
        TENANT,
        "--project-id",
        PROJECT,
        "--warm",
        warm,
    ]);
    command
}

fn successful_output(mut command: Command, label: &str) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{label}: {error}"));
    assert!(
        output.status.success(),
        "{label} failed\nstderr:\n{}\nstdout:\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    output
}

fn successful_json(command: Command, label: &str) -> (Value, String) {
    let output = successful_output(command, label);
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 CLI output");
    let value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("{label} returned invalid JSON: {error}\n{stdout}"));
    (value, stdout)
}

fn failed_output(mut command: Command, label: &str) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{label}: {error}"));
    assert!(
        !output.status.success(),
        "{label} unexpectedly succeeded:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    output
}

fn start_worker(data_dir: &Path, project_dir: &Path) -> (WorkerGuard, u32) {
    let mut command = base_command(data_dir, project_dir);
    command
        .env("AIO_HARNESS", "codex")
        .env("CODEX_THREAD_ID", "worker-starter-thread")
        .args(["warm", "start"]);
    let (value, _) = successful_json(command, "start warm worker");
    let pid = value
        .get("pid")
        .and_then(Value::as_u64)
        .or_else(|| value.pointer("/result/pid").and_then(Value::as_u64))
        .and_then(|pid| u32::try_from(pid).ok())
        .or_else(|| warm_pids(data_dir).into_iter().next())
        .expect("warm worker PID");
    (
        WorkerGuard {
            data_dir: data_dir.to_path_buf(),
        },
        pid,
    )
}

fn worker_pid(data_dir: &Path, project_dir: &Path) -> u32 {
    let mut command = base_command(data_dir, project_dir);
    command.args(["warm", "status"]);
    let (value, _) = successful_json(command, "read warm worker status");
    value
        .get("pid")
        .and_then(Value::as_u64)
        .or_else(|| value.pointer("/result/pid").and_then(Value::as_u64))
        .and_then(|pid| u32::try_from(pid).ok())
        .or_else(|| warm_pids(data_dir).into_iter().next())
        .expect("running warm worker PID")
}

fn record_event(data_dir: &Path, project_dir: &Path, thread_id: &str, event: Value) -> Value {
    let mut command = experience_command(data_dir, project_dir, thread_id, "required");
    command
        .args(["record", "--json"])
        .arg(json!({"event": event}).to_string());
    successful_json(command, "record experience event").0
}

fn record_problem(
    data_dir: &Path,
    project_dir: &Path,
    thread_id: &str,
    description: &str,
    symptom_terms: &[&str],
) -> Value {
    record_event(
        data_dir,
        project_dir,
        thread_id,
        json!({
            "kind": "problem",
            "description": description,
            "symptom_terms": symptom_terms,
        }),
    )
}

fn record_attempt(
    data_dir: &Path,
    project_dir: &Path,
    thread_id: &str,
    problem_id: &str,
    previous_attempt_id: Option<&str>,
    action: &str,
) -> Value {
    record_event(
        data_dir,
        project_dir,
        thread_id,
        json!({
            "kind": "attempt",
            "problem_id": problem_id,
            "previous_attempt_id": previous_attempt_id,
            "action": action,
        }),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_check(
    data_dir: &Path,
    project_dir: &Path,
    thread_id: &str,
    attempt_id: &str,
    evidence: &[&Path],
    timeout_seconds: u64,
    program: &Path,
    arguments: &[&Path],
) -> (Value, String) {
    successful_json(
        check_command(
            data_dir,
            project_dir,
            thread_id,
            PROJECT,
            attempt_id,
            evidence,
            timeout_seconds,
            program,
            arguments,
        ),
        "run experience check",
    )
}

#[allow(clippy::too_many_arguments)]
fn check_command(
    data_dir: &Path,
    project_dir: &Path,
    thread_id: &str,
    project_id: &str,
    attempt_id: &str,
    evidence: &[&Path],
    timeout_seconds: u64,
    program: &Path,
    arguments: &[&Path],
) -> Command {
    let mut command = client_command(data_dir, project_dir, thread_id);
    command.args([
        "experience",
        "--tenant-id",
        TENANT,
        "--project-id",
        project_id,
        "--warm",
        "required",
    ]);
    command.arg("check").arg(attempt_id);
    for path in evidence {
        command.arg("--evidence").arg(path);
    }
    command
        .arg("--timeout-seconds")
        .arg(timeout_seconds.to_string())
        .arg("--")
        .arg(program);
    for argument in arguments {
        command.arg(argument);
    }
    command
}

fn get_case(
    data_dir: &Path,
    project_dir: &Path,
    thread_id: &str,
    problem_id: &str,
    warm: &str,
) -> Value {
    let mut command = experience_command(data_dir, project_dir, thread_id, warm);
    command.args(["get", problem_id]);
    successful_json(command, "get experience case").0
}

fn find_lesson(
    data_dir: &Path,
    project_dir: &Path,
    symptom: &str,
    machine: &str,
    version: &str,
) -> Value {
    let mut command = experience_command(
        data_dir,
        project_dir,
        "codex-thread-later-session",
        "required",
    );
    command.arg("find").arg(symptom).args([
        "--machine",
        machine,
        "--tool",
        "repairer",
        "--version",
        version,
    ]);
    successful_json(command, "find experience lesson").0
}

fn artifact_id(value: &Value) -> &str {
    value["artifact_id"].as_str().expect("artifact_id")
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn wait_until_process_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let proc_path = Path::new("/proc").join(pid.to_string());
    while Instant::now() < deadline {
        if !proc_path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    !proc_path.exists()
}

fn wait_until_file_exists(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    path.exists()
}

fn example_case() -> Value {
    json!({
        "problem": "uv cache is read-only in the Codex sandbox",
        "symptoms": ["uv", "cache", "read-only", "os error 30"],
        "failed": ["retry with the default cache"],
        "fix": "set UV_CACHE_DIR to a turn-local directory",
        "check": {
            "method": "observed",
            "result": "uv run returned 0",
            "command": "uv run python -c 'print(1)'"
        },
        "applies_when": {"tool": "uv", "sandbox": "codex workspace-write"},
        "evidence": ["docs/handoffs/2026-10-17_uv-cache.md"],
        "visibility": "shared"
    })
}

fn write_case(dir: &Path, name: &str, case: &Value) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, serde_json::to_vec_pretty(case).unwrap()).unwrap();
    path
}

fn note_command(data_dir: &Path, project_dir: &Path, project: &str, warm: &str) -> Command {
    let mut command = client_command(data_dir, project_dir, "codex-thread-note");
    command.args([
        "experience",
        "--tenant-id",
        TENANT,
        "--project-id",
        project,
        "--warm",
        warm,
    ]);
    command
}

fn note_case(
    data_dir: &Path,
    project_dir: &Path,
    project: &str,
    file: &Path,
    extra: &[&str],
) -> Value {
    let mut command = note_command(data_dir, project_dir, project, "off");
    command.arg("note").arg(file).args(extra);
    successful_json(command, "experience note").0
}

fn find_in(
    data_dir: &Path,
    project_dir: &Path,
    project: &str,
    query: &str,
    extra: &[&str],
) -> Value {
    let mut command = note_command(data_dir, project_dir, project, "off");
    command
        .arg("find")
        .arg(query)
        .args(["--tool", "uv"])
        .args(extra);
    successful_json(command, "experience find").0
}

fn get_in(data_dir: &Path, project_dir: &Path, project: &str, problem_id: &str) -> Command {
    let mut command = note_command(data_dir, project_dir, project, "off");
    command.args(["get", problem_id]);
    command
}

fn experience_in(data_dir: &Path, project_dir: &Path, project: &str, args: &[&str]) -> Command {
    let mut command = note_command(data_dir, project_dir, project, "off");
    command.args(args);
    command
}

fn store_counts(data_dir: &Path) -> (i64, i64) {
    let connection = Connection::open(data_dir.join("metadata.db")).unwrap();
    let count = |table: &str| -> i64 {
        connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    (count("chunks"), count("task_artifacts"))
}

fn event_kinds(case: &Value) -> Vec<&str> {
    case["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["experience"]["kind"].as_str().unwrap())
        .collect()
}

#[test]
fn repair_recall_privacy_timeout_and_transfer_work_through_cli() {
    let env = CliEnv::with_scope();
    let imported_project_dir = env.temp.path().join("imported-project");
    let imported_data_dir = env.temp.path().join("imported-data");
    std::fs::create_dir_all(&imported_project_dir).unwrap();
    write_project_scope(&imported_project_dir);
    let data_dir = &env.data_dir;
    let project_dir = &env.project_dir;

    let checker = env.temp.path().join("assert_repaired");
    write_executable(
        &checker,
        "#!/bin/sh\nsecret=$(cat \"$2\")\nprintf '%s' \"$secret\"\ngrep -qx 'repaired' \"$1\"\n",
    );
    let mutator = env.temp.path().join("mutate_source");
    write_executable(
        &mutator,
        "#!/bin/sh\nprintf 'changed-during-check\\n' >> \"$1\"\n",
    );
    let sleeper = env.temp.path().join("spawn_descendant");
    write_executable(
        &sleeper,
        "#!/bin/sh\nsleep 30 &\nprintf '%s\\n' \"$!\" > \"$1\"\nwait\n",
    );

    let target = project_dir.join("repair-target.txt");
    let secret_file = project_dir.join("check-input.txt");
    let synthetic_secret = "synthetic-secret-output-must-not-persist";
    std::fs::write(&target, "broken\n").unwrap();
    std::fs::write(&secret_file, synthetic_secret).unwrap();

    let (_worker, initial_worker_pid) = start_worker(data_dir, project_dir);

    let problem = record_problem(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        "Repair checksum mismatch in generated output",
        &["checksum", "mismatch", "generated", "output"],
    );
    let problem_id = artifact_id(&problem).to_string();
    assert_eq!(
        problem.pointer("/provenance/execution/native_thread_id"),
        Some(&Value::String(THREAD_ORIGIN.to_string()))
    );

    let first_attempt = record_attempt(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        &problem_id,
        None,
        "Regenerate without fixing the source input",
    );
    let first_attempt_id = artifact_id(&first_attempt).to_string();
    let (failed_check, failed_check_stdout) = run_check(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        &first_attempt_id,
        &[&target],
        5,
        &checker,
        &[&target, &secret_file],
    );
    assert_eq!(failed_check["status"], "failed");
    assert_eq!(
        failed_check.pointer("/experience/stdout_sha256"),
        Some(&Value::String(sha256(synthetic_secret.as_bytes())))
    );
    assert!(!failed_check_stdout.contains(synthetic_secret));

    let second_attempt = record_attempt(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        &problem_id,
        Some(&first_attempt_id),
        "Repair the source file before regenerating",
    );
    let second_attempt_id = artifact_id(&second_attempt).to_string();
    assert_eq!(
        second_attempt.pointer("/provenance/execution/native_thread_id"),
        Some(&Value::String(THREAD_REPAIR.to_string()))
    );
    std::fs::write(&target, "repaired\n").unwrap();
    let (passing_check, passing_check_stdout) = run_check(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        &second_attempt_id,
        &[&target],
        5,
        &checker,
        &[&target, &secret_file],
    );
    assert_eq!(passing_check["status"], "passed");
    assert_eq!(
        passing_check.pointer("/experience/stdout_sha256"),
        Some(&Value::String(sha256(synthetic_secret.as_bytes())))
    );
    assert!(!passing_check_stdout.contains(synthetic_secret));
    let passing_check_id = artifact_id(&passing_check).to_string();

    let independent_assertion = Command::new(&checker)
        .arg(&target)
        .arg(&secret_file)
        .output()
        .expect("run independent repaired-file assertion");
    assert!(independent_assertion.status.success());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "repaired\n");

    let lesson = record_event(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        json!({
            "kind": "lesson",
            "problem_id": problem_id,
            "supporting_check_id": passing_check_id,
            "guidance": "Repair the source input before regenerating checksum output.",
            "symptom_terms": ["checksum", "mismatch", "generated", "output"],
            "applicability": {
                "machine": "sim-machine",
                "tool": "repairer",
                "version": "1.0"
            },
            "visibility": "project"
        }),
    );
    let lesson_id = artifact_id(&lesson).to_string();

    let matched = find_lesson(
        data_dir,
        project_dir,
        "generated checksum mismatch",
        "sim-machine",
        "1.0",
    );
    assert_eq!(matched["status"], "matches");
    assert_eq!(matched["lessons"][0]["artifact"]["artifact_id"], lesson_id);
    for (symptom, machine, version) in [
        ("generated checksum mismatch", "wrong-machine", "1.0"),
        ("generated checksum mismatch", "sim-machine", "2.0"),
        ("unrelated volcanic banana", "sim-machine", "1.0"),
    ] {
        let abstention = find_lesson(data_dir, project_dir, symptom, machine, version);
        assert_eq!(abstention["status"], "abstain");
        assert_eq!(abstention["reason"]["reason"], "no_match");
    }

    let case = get_case(
        data_dir,
        project_dir,
        "codex-thread-later-session",
        &problem_id,
        "required",
    );
    let case_json = serde_json::to_string(&case).unwrap();
    assert!(!case_json.contains(synthetic_secret));
    let linked_attempt = case["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["artifact_id"] == second_attempt_id)
        .unwrap();
    assert_eq!(
        linked_attempt["experience"]["previous_attempt_id"],
        first_attempt_id
    );

    let changed_source = project_dir.join("changed-source.txt");
    std::fs::write(&changed_source, "stable\n").unwrap();
    let changed_problem = record_problem(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        "Reject lessons when source changes during verification",
        &["source", "changed", "verification"],
    );
    let changed_problem_id = artifact_id(&changed_problem).to_string();
    let changed_attempt = record_attempt(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        &changed_problem_id,
        None,
        "Run a mutating verifier",
    );
    let (changed_check, _) = run_check(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        artifact_id(&changed_attempt),
        &[&changed_source],
        5,
        &mutator,
        &[&changed_source],
    );
    assert_eq!(changed_check["status"], "source_unverified");
    assert_ne!(
        changed_check.pointer("/experience/source_before/sha256"),
        changed_check.pointer("/experience/source_after/sha256")
    );
    let mut unsupported_lesson =
        experience_command(data_dir, project_dir, THREAD_REPAIR, "required");
    unsupported_lesson.args(["record", "--json"]).arg(
        json!({
            "event": {
                "kind": "lesson",
                "problem_id": changed_problem_id,
                "supporting_check_id": artifact_id(&changed_check),
                "guidance": "Trust the mutating check.",
                "symptom_terms": ["source", "changed", "verification"]
            }
        })
        .to_string(),
    );
    let unsupported = failed_output(unsupported_lesson, "record unsupported lesson");
    assert!(String::from_utf8_lossy(&unsupported.stderr)
        .contains("supporting check must have exit_code 0"));

    let timeout_problem = record_problem(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        "Bound verifier descendants on timeout",
        &["timeout", "descendant", "verifier"],
    );
    let timeout_problem_id = artifact_id(&timeout_problem).to_string();
    let timeout_attempt = record_attempt(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        &timeout_problem_id,
        None,
        "Run a verifier that leaves a child process",
    );
    let timeout_pid_file = project_dir.join("timeout-child.pid");
    let timeout_started = Instant::now();
    let (timeout_check, _) = run_check(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        artifact_id(&timeout_attempt),
        &[&target],
        1,
        &sleeper,
        &[&timeout_pid_file],
    );
    assert!(timeout_started.elapsed() < Duration::from_secs(10));
    assert_eq!(timeout_check["status"], "timed_out");
    assert_eq!(timeout_check["experience"]["timed_out"], true);
    let descendant_pid: u32 = std::fs::read_to_string(&timeout_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(wait_until_process_gone(
        descendant_pid,
        Duration::from_secs(3)
    ));

    let run_search = |thread: &str, query: &str| {
        let mut cmd = client_command(data_dir, project_dir, thread);
        cmd.args([
            "search",
            "--warm",
            "required",
            "--tenant-id",
            TENANT,
            "--project-id",
            PROJECT,
            "--query",
            query,
            "--k",
            "2",
            "--compact",
        ]);
        let (val, _) = successful_json(cmd, "search");
        assert!(!val["results"].as_array().unwrap().is_empty());
        val["retrieval_episode_id"].as_str().unwrap().to_string()
    };
    let origin_episode = run_search(THREAD_ORIGIN, "checksum mismatch repair");
    let repair_episode = run_search(THREAD_REPAIR, "generated output source repair");

    let connection = Connection::open(data_dir.join("metadata.db")).unwrap();
    for (episode_id, expected_thread) in [
        (&origin_episode, THREAD_ORIGIN),
        (&repair_episode, THREAD_REPAIR),
    ] {
        let stored_thread: String = connection
            .query_row(
                "SELECT thread_id FROM retrieval_episodes WHERE episode_id = ?1",
                [episode_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_thread, expected_thread);
        assert_ne!(stored_thread, "worker-starter-thread");
    }
    drop(connection);
    assert_eq!(worker_pid(data_dir, project_dir), initial_worker_pid);

    let bundle_path = env.temp.path().join("experience-bundle.json");
    let mut export = experience_command(data_dir, project_dir, "codex-thread-export", "required");
    export
        .arg("--output")
        .arg(&bundle_path)
        .arg("export")
        .args([&problem_id, &changed_problem_id, &timeout_problem_id]);
    successful_output(export, "export experience bundle");
    let bundle_text = std::fs::read_to_string(&bundle_path).unwrap();
    assert!(!bundle_text.contains(synthetic_secret));
    let bundle: Value = serde_json::from_str(&bundle_text).unwrap();
    let artifact_count = bundle["artifacts"].as_array().unwrap().len();
    assert_eq!(artifact_count, 12);

    let mut import = experience_command(
        &imported_data_dir,
        &imported_project_dir,
        "codex-thread-import",
        "off",
    );
    import.arg("import").arg(&bundle_path);
    let (first_import, _) = successful_json(import, "import experience bundle");
    assert_eq!(
        first_import["inserted_artifact_ids"]
            .as_array()
            .unwrap()
            .len(),
        artifact_count
    );
    assert!(first_import["replayed_artifact_ids"]
        .as_array()
        .unwrap()
        .is_empty());

    let mut replay = experience_command(
        &imported_data_dir,
        &imported_project_dir,
        "codex-thread-import",
        "off",
    );
    replay.arg("import").arg(&bundle_path);
    let (replay, _) = successful_json(replay, "replay experience bundle");
    assert!(replay["inserted_artifact_ids"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        replay["replayed_artifact_ids"].as_array().unwrap().len(),
        artifact_count
    );

    let imported_case = get_case(
        &imported_data_dir,
        &imported_project_dir,
        "codex-thread-import",
        &problem_id,
        "off",
    );
    assert_eq!(imported_case, case);
}

#[test]
fn interrupted_and_invalid_checks_stop_before_leaking_side_effects() {
    let env = CliEnv::with_scope();
    let data_dir = &env.data_dir;
    let project_dir = &env.project_dir;

    let self_signal = env.temp.path().join("self_signal");
    write_executable(&self_signal, "#!/bin/sh\nkill -TERM $$\n");
    let marker_writer = env.temp.path().join("write_marker");
    write_executable(&marker_writer, "#!/bin/sh\nprintf 'ran\\n' > \"$1\"\n");
    let descendant_spawner = env.temp.path().join("interrupt_descendant");
    write_executable(
        &descendant_spawner,
        "#!/bin/sh\nsleep 30 &\nprintf '%s\\n' \"$!\" > \"$1\"\nwait\n",
    );
    let evidence = project_dir.join("evidence.txt");
    std::fs::write(&evidence, "stable\n").unwrap();

    let (_worker, _) = start_worker(data_dir, project_dir);
    let problem = record_problem(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        "Keep explicit checks bounded and scoped",
        &["check", "process", "scope"],
    );
    let problem_id = artifact_id(&problem).to_string();
    let first_attempt = record_attempt(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        &problem_id,
        None,
        "Run a checker that terminates by signal",
    );
    let first_attempt_id = artifact_id(&first_attempt).to_string();
    let (signaled_check, _) = run_check(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        &first_attempt_id,
        &[&evidence],
        5,
        &self_signal,
        &[],
    );
    assert_eq!(signaled_check["status"], "failed");
    assert_eq!(signaled_check["experience"]["timed_out"], false);
    assert!(signaled_check["experience"]["exit_code"].is_null());

    let second_attempt = record_attempt(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        &problem_id,
        Some(&first_attempt_id),
        "Run a bounded checker",
    );
    let second_attempt_id = artifact_id(&second_attempt).to_string();

    let stale_marker = project_dir.join("stale-check-ran");
    failed_output(
        check_command(
            data_dir,
            project_dir,
            THREAD_REPAIR,
            PROJECT,
            &first_attempt_id,
            &[&evidence],
            5,
            &marker_writer,
            &[&stale_marker],
        ),
        "reject stale check before execution",
    );
    assert!(!stale_marker.exists());

    let wrong_scope_marker = project_dir.join("wrong-scope-check-ran");
    failed_output(
        check_command(
            data_dir,
            project_dir,
            THREAD_REPAIR,
            "different-project",
            &second_attempt_id,
            &[&evidence],
            5,
            &marker_writer,
            &[&wrong_scope_marker],
        ),
        "reject wrong-scope check before execution",
    );
    assert!(!wrong_scope_marker.exists());

    let descendant_pid_file = project_dir.join("interrupt-child.pid");
    let mut interrupted = check_command(
        data_dir,
        project_dir,
        THREAD_REPAIR,
        PROJECT,
        &second_attempt_id,
        &[&evidence],
        5,
        &descendant_spawner,
        &[&descendant_pid_file],
    );
    interrupted.stdout(Stdio::piped()).stderr(Stdio::piped());
    let client = interrupted
        .spawn()
        .expect("spawn interruptible memd client");
    assert!(wait_until_file_exists(
        &descendant_pid_file,
        Duration::from_secs(5)
    ));
    let descendant_pid: u32 = std::fs::read_to_string(&descendant_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let signal_result = unsafe { libc::kill(client.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(signal_result, 0);
    let output = client.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("check interrupted before a complete receipt was available"));
    assert!(wait_until_process_gone(
        descendant_pid,
        Duration::from_secs(3)
    ));
}

#[test]
fn note_records_an_observed_case_that_find_and_get_label() {
    let env = CliEnv::new();
    let file = env.write_case("case.json", &example_case());

    let note = env.note(PROJECT_A, &file, &[]);
    let problem_id = note["problem_id"].as_str().expect("problem_id").to_string();
    let lesson_id = note["lesson_id"].as_str().expect("lesson_id").to_string();
    assert_eq!(note["evidence"], "observed");
    assert_eq!(note["replay"], false);

    let found = env.find(PROJECT_A, "uv cache read-only", &[]);
    assert_eq!(found["status"], "matches", "{found}");
    let hit = &found["lessons"][0];
    assert_eq!(hit["evidence"], "observed");
    assert_eq!(hit["failed_attempts"], example_case()["failed"]);
    assert_eq!(hit["artifact"]["artifact_id"], lesson_id);
    let lesson = &hit["artifact"]["experience"];
    assert_eq!(
        lesson["guidance"],
        "set UV_CACHE_DIR to a turn-local directory"
    );
    assert_eq!(lesson["evidence"], "observed");
    assert_eq!(lesson["visibility"], "shared");
    assert_eq!(lesson["applicability"]["tool"], "uv");
    assert_eq!(lesson["context"]["sandbox"], "codex workspace-write");
    assert_eq!(lesson["links"][0], "docs/handoffs/2026-10-17_uv-cache.md");
    assert_eq!(lesson["symptom_terms"][3], "os error 30");

    let (case, _) = successful_json(env.get(PROJECT_A, &problem_id), "experience get");
    assert_eq!(case["resolution_state"], "resolved");
    assert_eq!(case["current_lessons"][0]["artifact_id"], lesson_id);
    assert_eq!(event_kinds(&case), FULL_KINDS);
    let events = case["events"].as_array().unwrap();
    assert_eq!(
        events[0]["experience"]["description"],
        example_case()["problem"]
    );
    assert_eq!(
        events[1]["experience"]["action"],
        "retry with the default cache"
    );
    assert_eq!(events[1]["experience"]["ordinal"], 1);
    assert_eq!(
        events[2]["experience"]["action"],
        "set UV_CACHE_DIR to a turn-local directory"
    );
    assert_eq!(events[2]["experience"]["ordinal"], 2);
    assert_eq!(
        events[2]["experience"]["previous_attempt_id"],
        events[1]["artifact_id"]
    );
    assert_eq!(events[3]["status"], "observed");
    assert_eq!(
        events[3]["experience"]["attempt_id"],
        events[2]["artifact_id"]
    );
    assert_eq!(events[3]["experience"]["result"], "uv run returned 0");
    assert_eq!(
        events[3]["experience"]["command"],
        "uv run python -c 'print(1)'"
    );
}

#[test]
fn find_excludes_only_negative_net_outcomes_on_request() {
    let env = CliEnv::new();
    let mut keep = Vec::new();
    for (fix, outcomes) in [
        ("Use scratch", vec!["--helped"]),
        ("Change directory", vec![]),
        ("Switch disks", vec!["--helped", "--failed"]),
    ] {
        let mut case = example_case();
        case["fix"] = json!(fix);
        let note = env.note(PROJECT_A, &env.write_case("case.json", &case), &[]);
        for flag in &outcomes {
            successful_output(
                env.experience(
                    PROJECT_A,
                    &["outcome", note["problem_id"].as_str().unwrap(), flag],
                ),
                "outcome",
            );
        }
        if !outcomes.contains(&"--failed") {
            keep.push(note["lesson_id"].clone());
        }
    }
    assert_eq!(
        env.find(PROJECT_A, "uv", &[])["lessons"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let filtered = env.find(PROJECT_A, "uv", &["--exclude-failing"]);
    let ids: Vec<_> = filtered["lessons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["artifact"]["artifact_id"].clone())
        .collect();
    assert_eq!(ids, keep);
}

#[test]
fn evolve_resets_recall_and_reflection_but_keeps_outcome_history() {
    let env = CliEnv::new();
    let mut case = example_case();
    let note = env.note(PROJECT_A, &env.write_case("case.json", &case), &[]);
    let id = note["problem_id"].as_str().unwrap();
    let run = |args: &[&str]| successful_json(env.experience(PROJECT_A, args), "experience").0;
    let find = || env.find(PROJECT_A, "uv", &["--exclude-failing"]);
    for _ in 0..3 {
        run(&["outcome", id, "--failed"]);
    }
    assert_eq!(find()["status"], "abstain");
    assert_eq!(
        run(&["reflect"])["failing_cases"][0]["outcomes"]["failed"],
        3
    );

    case["fix"] = json!("use a writable project directory");
    let evolved = env.evolve(PROJECT_A, id, &case);
    let hit = &find()["lessons"][0];
    assert_eq!(hit["artifact"]["artifact_id"], evolved["lesson_id"]);
    assert!(hit.get("outcomes").is_none());
    let reflection = run(&["reflect"]);
    assert_eq!(reflection["failing_cases"], json!([]));
    assert_eq!(reflection["zero_reuse_count"], 1);

    assert_eq!(
        run(&["outcome", id, "--helped"])["lesson_id"],
        evolved["lesson_id"]
    );
    assert_eq!(
        find()["lessons"][0]["outcomes"],
        json!({"helped": 1, "failed": 0, "not_applicable": 0})
    );
    case["fix"] = json!("select a writable cache on the current host");
    env.evolve(PROJECT_A, id, &case);
    assert!(find()["lessons"][0].get("outcomes").is_none());
    assert_eq!(
        run(&["reflect", "--min-helped", "1"])["promote_candidates"],
        json!([])
    );
    let history = run(&["get", id]);
    assert_eq!(
        history["outcomes"],
        json!({"helped": 1, "failed": 3, "not_applicable": 0})
    );
    assert_eq!(
        event_kinds(&history)
            .into_iter()
            .filter(|kind| *kind == "outcome")
            .count(),
        4
    );
}

#[test]
fn evolve_inherits_visibility_unless_explicitly_changed() {
    let env = CliEnv::new();
    let mut case = example_case();
    case["visibility"] = json!("project");
    let note = env.note(PROJECT_A, &env.write_case("private.json", &case), &[]);
    let id = note["problem_id"].as_str().unwrap();
    let other = || env.find(PROJECT_B, "uv", &[]);
    case.as_object_mut().unwrap().remove("visibility");
    case["fix"] = json!("use a project cache");
    env.evolve(PROJECT_A, id, &case);
    assert_eq!(other()["status"], "abstain");
    failed_output(env.get(PROJECT_B, id), "private evolved case");
    let own = env.find(PROJECT_A, "uv", &[]);
    assert_eq!(
        own["lessons"][0]["artifact"]["experience"]["replacement"]["visibility"],
        "project"
    );

    case["visibility"] = json!("shared");
    let shared = env.evolve(PROJECT_A, id, &case);
    assert_eq!(
        other()["lessons"][0]["artifact"]["artifact_id"],
        shared["lesson_id"]
    );
    case.as_object_mut().unwrap().remove("visibility");
    case["fix"] = json!("use a writable project cache");
    env.evolve(PROJECT_A, id, &case);
    assert_eq!(other()["status"], "matches");
    case["visibility"] = json!("project");
    env.evolve(PROJECT_A, id, &case);
    assert_eq!(other()["status"], "abstain");
}

#[test]
fn evolve_retry_does_not_append_or_erase_earned_outcomes() {
    let env = CliEnv::new();
    let mut case = example_case();
    let note = env.note(PROJECT_A, &env.write_case("case.json", &case), &[]);
    let id = note["problem_id"].as_str().unwrap();
    case["fix"] = json!("use a writable project cache");
    case["failed"] = json!(["clear cache"]);
    let first = env.evolve(PROJECT_A, id, &case);
    successful_output(
        env.experience(PROJECT_A, &["outcome", id, "--helped"]),
        "helped",
    );
    let before = store_counts(&env.data_dir);
    let retry = env.evolve(PROJECT_A, id, &case);
    assert_eq!(store_counts(&env.data_dir), before);
    assert_eq!(first["replay"], false);
    assert_eq!(retry["replay"], true);
    assert_eq!(retry["lesson_id"], first["lesson_id"]);
    assert_eq!(retry["check_id"], first["check_id"]);
    assert_eq!(retry["appended_attempt_ids"], json!([]));
    assert_eq!(retry["superseded_lesson_ids"], json!([]));
    assert_eq!(retry["rows_written"], 0);
    assert_eq!(
        env.find(PROJECT_A, "uv", &[])["lessons"][0]["outcomes"]["helped"],
        1
    );

    case["failed"] = json!(["switch disks"]);
    assert_eq!(env.evolve(PROJECT_A, id, &case)["replay"], false);
    case["check"]["result"] = json!("passed a second check");
    assert_eq!(env.evolve(PROJECT_A, id, &case)["replay"], false);
    case["evidence"] = json!(["new evidence"]);
    assert_eq!(env.evolve(PROJECT_A, id, &case)["replay"], false);
}

#[test]
fn evolve_from_stdin_keeps_history_and_updates_recall_and_memory_md() {
    let env = CliEnv::new();
    let mut case = example_case();
    let note = env.note(
        PROJECT_A,
        &env.write_case("case.json", &case),
        &["--compact"],
    );
    let id = note["problem_id"].as_str().unwrap();
    let old_fix = case["fix"].clone();
    case["failed"] = json!([case["failed"][0], old_fix, "clear cache", "clear cache"]);
    case["fix"] = json!("use a writable project directory");
    let mut child = env
        .experience(
            PROJECT_A,
            &["evolve", id, "-", "--compact", "--shared-id", "EXP-22"],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(case.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let evolved: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(evolved["problem_id"], id);
    assert_eq!(evolved["superseded_lesson_ids"], json!([note["lesson_id"]]));
    assert_eq!(evolved["evidence"], "observed");
    assert_eq!(evolved["rows_written"], 1);
    assert_eq!(store_counts(&env.data_dir), (2, 10));
    let found = env.find(PROJECT_A, "uv cache", &[]);
    assert_eq!(found["lessons"].as_array().unwrap().len(), 1);
    let hit = &found["lessons"][0];
    assert_eq!(hit["artifact"]["artifact_id"], evolved["lesson_id"]);
    assert_eq!(
        hit["artifact"]["experience"]["replacement"]["guidance"],
        case["fix"]
    );
    assert_eq!(hit["shared_id"], "EXP-22");
    assert_eq!(
        hit["failed_attempts"],
        json!([case["failed"][0], old_fix, "clear cache"])
    );
    let (history, _) = successful_json(env.get(PROJECT_A, id), "get evolved case");
    assert_eq!(
        event_kinds(&history),
        [
            FULL_KINDS.as_slice(),
            &[
                "attempt",
                "attempt",
                "attempt",
                "observed_check",
                "correction"
            ]
        ]
        .concat()
    );
    let events = &history["events"];
    assert_eq!(
        events[5]["experience"]["previous_attempt_id"],
        note["attempt_ids"][1]
    );
    assert_eq!(
        evolved["appended_attempt_ids"],
        json!([
            events[5]["artifact_id"],
            events[6]["artifact_id"],
            events[7]["artifact_id"]
        ])
    );
    assert_eq!(events[5]["experience"]["action"], old_fix);
    assert_eq!(
        events[8]["experience"]["attempt_id"],
        events[7]["artifact_id"]
    );
    assert_eq!(events[9]["experience"]["supersedes_id"], note["lesson_id"]);
    assert_eq!(
        events[9]["experience"]["replacement"]["supporting_check_id"],
        evolved["check_id"]
    );
    assert_eq!(history["current_lessons"], json!([events[9]]));

    let mut digest = base_command(&env.data_dir, &env.project_dir);
    digest
        .args([
            "memory-md",
            "--tenant-id",
            TENANT,
            "--project-id",
            PROJECT_A,
            "--project-dir",
        ])
        .arg(&env.project_dir)
        .args(["--output", "memory.md"]);
    successful_output(digest, "memory-md after evolution");
    let md = std::fs::read_to_string(env.project_dir.join("memory.md")).unwrap();
    assert!(md.contains(case["fix"].as_str().unwrap()), "{md}");
    assert!(!md.contains(old_fix.as_str().unwrap()), "{md}");

    let file = env.temp.path().join("sync.jsonl");
    std::fs::write(&file, json!({"case":case,"shared_id":"EXP-22"}).to_string()).unwrap();
    let report = env.note(PROJECT_A, &file, &["--jsonl"]);
    assert_eq!(report["replayed"], 1, "{report}");
    let replay = env.note(
        PROJECT_A,
        &env.write_case("sync.json", &case),
        &["--shared-id", "EXP-22"],
    );
    assert_eq!(replay["problem_id"], id);
    assert_eq!(replay["replay"], true);
    assert_eq!(store_counts(&env.data_dir), (2, 10));
}

#[test]
fn warm_evolve_and_direct_operation_replace_the_cached_lesson() {
    let env = CliEnv::with_scope();
    let mut case = example_case();
    case["visibility"] = json!("project");
    let note = env.note(PROJECT, &env.write_case("case.json", &case), &[]);
    let id = note["problem_id"].as_str().unwrap();
    let (_guard, pid) = start_worker(&env.data_dir, &env.project_dir);
    let warm = |args: &[&str]| {
        let mut command =
            experience_command(&env.data_dir, &env.project_dir, THREAD_REPAIR, "required");
        command.args(args);
        successful_json(command, "warm experience").0
    };
    let find = || warm(&["find", "uv cache"]);
    assert_eq!(
        find()["lessons"][0]["artifact"]["artifact_id"],
        note["lesson_id"]
    );
    case["fix"] = json!("change the project cache path");
    case.as_object_mut().unwrap().remove("visibility");
    let mut auto = experience_command(&env.data_dir, &env.project_dir, THREAD_REPAIR, "auto");
    auto.args(["evolve", id])
        .arg(env.write_case("improved.json", &case));
    let evolved = successful_json(auto, "warm evolve").0;
    let found = find();
    assert_eq!(found["lessons"].as_array().unwrap().len(), 1);
    assert_eq!(
        found["lessons"][0]["artifact"]["artifact_id"],
        evolved["lesson_id"]
    );
    assert_eq!(
        found["lessons"][0]["artifact"]["provenance"]["execution"]["native_thread_id"],
        THREAD_REPAIR
    );
    let evidence = env.project_dir.join("cache-config");
    std::fs::write(&evidence, "project cache path").unwrap();
    let (check, _) = run_check(
        &env.data_dir,
        &env.project_dir,
        THREAD_REPAIR,
        evolved["appended_attempt_ids"][0].as_str().unwrap(),
        &[&evidence],
        5,
        Path::new("test"),
        &[Path::new("-s"), &evidence],
    );
    assert_eq!(check["status"], "passed");
    case["check"] = json!({"method": "executed", "result": "config present", "receipt_id": check["artifact_id"]});
    let mut call = client_command(&env.data_dir, &env.project_dir, THREAD_REPAIR);
    call.args(["call", "experience.evolve", "--warm", "required", "--json"])
        .arg(
            json!({
                "tenant_id": TENANT, "project_id": PROJECT, "problem_id": id, "case": case
            })
            .to_string(),
        );
    let result = successful_json(call, "experience.evolve").0;
    assert_eq!(result["check_id"], check["artifact_id"]);
    assert_eq!(result["appended_attempt_ids"], json!([]));
    assert_eq!(result["evidence"], "executed");
    assert_eq!(
        result["superseded_lesson_ids"],
        json!([evolved["lesson_id"]])
    );
    let promoted = find();
    assert_eq!(
        promoted["lessons"][0]["artifact"]["artifact_id"],
        result["lesson_id"]
    );
    assert_eq!(promoted["lessons"][0]["evidence"], "executed");
    assert_eq!(
        promoted["lessons"][0]["artifact"]["experience"]["replacement"]["visibility"],
        "project"
    );
    assert_eq!(worker_pid(&env.data_dir, &env.project_dir), pid);
}

#[test]
fn note_emit_validates_and_prints_without_opening_store() {
    let env = CliEnv::new();
    let minimal = json!({
        "problem": "sstat rejects -M on Dori",
        "symptoms": ["sstat"],
        "fix": "use sacct",
        "check": {"method": "executed", "result": "sacct returned rows"}
    });
    let file = env.write_case("minimal.json", &minimal);

    let mut command = base_command(&env.data_dir, &env.project_dir);
    command
        .args(["experience", "note"])
        .arg(&file)
        .arg("--emit");
    let (canonical, _) = successful_json(command, "emit minimal case");
    assert_eq!(
        canonical,
        json!({
            "problem": "sstat rejects -M on Dori",
            "symptoms": ["sstat"],
            "failed": [],
            "fix": "use sacct",
            "check": {"method": "executed", "result": "sacct returned rows"},
            "applies_when": {},
            "evidence": [],
            "visibility": "shared"
        })
    );
    assert!(!env.data_dir.exists(), "--emit must not create data dir");

    // `--compact --emit` also validates and creates nothing.
    let full_file = env.write_case("full.json", &example_case());
    let mut compact_emit = base_command(&env.data_dir, &env.project_dir);
    compact_emit
        .args(["experience", "note"])
        .arg(&full_file)
        .args(["--compact", "--emit"]);
    let (compact_canonical, _) = successful_json(compact_emit, "emit compact case");
    assert_eq!(compact_canonical, example_case());
    assert!(!env.data_dir.exists());

    // `-` reads the case from stdin.
    let mut stdin_cmd = base_command(&env.data_dir, &env.project_dir);
    stdin_cmd
        .args(["experience", "note", "-", "--emit"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = stdin_cmd.spawn().unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(example_case().to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let from_stdin: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(from_stdin, example_case());
    assert!(!env.data_dir.exists());
}

#[test]
fn note_rejects_invalid_and_null_fields_without_creating_store() {
    let env = CliEnv::new();
    let long = |n: usize| "x".repeat(n);

    let mut cases: Vec<(&str, Value, &str)> = Vec::new();
    let mut add = |label: &'static str, edit: &dyn Fn(&mut Value), expected: &'static str| {
        let mut case = example_case();
        edit(&mut case);
        cases.push((label, case, expected));
    };
    add("unknown top-level key", &|c| c["extra"] = json!(1), "extra");
    add(
        "unknown check key",
        &|c| c["check"]["note"] = json!("x"),
        "note",
    );
    add("empty problem", &|c| c["problem"] = json!(""), "problem");
    add(
        "long problem",
        &|c| c["problem"] = json!(long(301)),
        "problem",
    );
    add("no symptoms", &|c| c["symptoms"] = json!([]), "symptoms");
    add(
        "13 symptoms",
        &|c| c["symptoms"] = json!(vec!["s"; 13]),
        "symptoms",
    );
    add(
        "long symptom",
        &|c| c["symptoms"] = json!([long(81)]),
        "symptoms",
    );
    add("9 failed", &|c| c["failed"] = json!(vec!["f"; 9]), "failed");
    add(
        "long failed",
        &|c| c["failed"] = json!([long(301)]),
        "failed",
    );
    add("empty fix", &|c| c["fix"] = json!(""), "fix");
    add("long fix", &|c| c["fix"] = json!(long(1001)), "fix");
    add(
        "bad method",
        &|c| c["check"]["method"] = json!("guessed"),
        "guessed",
    );
    add(
        "empty result",
        &|c| c["check"]["result"] = json!(""),
        "result",
    );
    add(
        "long command",
        &|c| c["check"]["command"] = json!(long(301)),
        "command",
    );
    add(
        "receipt on observed",
        &|c| c["check"]["receipt_id"] = json!("abc"),
        "receipt_id",
    );
    add(
        "long receipt",
        &|c| {
            c["check"]["method"] = json!("executed");
            c["check"]["receipt_id"] = json!(long(81));
        },
        "receipt_id",
    );
    add(
        "bad applies_when key",
        &|c| c["applies_when"]["Tool"] = json!("uv"),
        "applies_when",
    );
    add(
        "9 applies_when keys",
        &|c| {
            c["applies_when"] = json!({
                "tool": "uv", "a": "1", "b": "1", "c": "1", "d": "1",
                "e": "1", "f": "1", "g": "1", "h": "1"
            })
        },
        "applies_when",
    );
    add(
        "long applies_when value",
        &|c| c["applies_when"]["os"] = json!(long(81)),
        "applies_when",
    );
    add(
        "version without tool",
        &|c| c["applies_when"] = json!({"version": "0.9"}),
        "version",
    );
    add(
        "9 evidence",
        &|c| c["evidence"] = json!(vec!["e"; 9]),
        "evidence",
    );
    add(
        "long evidence",
        &|c| c["evidence"] = json!([long(301)]),
        "evidence",
    );
    add(
        "bad visibility",
        &|c| c["visibility"] = json!("public"),
        "public",
    );

    for (label, case, expected) in cases {
        let file = env.write_case("bad.json", &case);
        let mut command = base_command(&env.data_dir, &env.project_dir);
        command
            .args(["experience", "note"])
            .arg(&file)
            .arg("--emit");
        let output = failed_output(command, label);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{label}: {stderr}");
    }

    // Body above 32 KiB rejected.
    let padded = env.temp.path().join("padded.json");
    let mut body = example_case().to_string();
    body.push_str(&" ".repeat(32 * 1024));
    std::fs::write(&padded, body).unwrap();
    let mut command = base_command(&env.data_dir, &env.project_dir);
    command
        .args(["experience", "note"])
        .arg(&padded)
        .arg("--emit");
    let output = failed_output(command, "body over 32 KiB");
    assert!(String::from_utf8_lossy(&output.stderr).contains("32 KiB"));

    // Explicit null on every optional field rejected for both --emit and live recording.
    let nulls: [(&str, CaseEdit); 6] = [
        ("check.command", |c| c["check"]["command"] = Value::Null),
        ("check.receipt_id", |c| {
            c["check"]["method"] = json!("executed");
            c["check"]["receipt_id"] = Value::Null;
        }),
        ("failed", |c| c["failed"] = Value::Null),
        ("applies_when", |c| c["applies_when"] = Value::Null),
        ("evidence", |c| c["evidence"] = Value::Null),
        ("visibility", |c| c["visibility"] = Value::Null),
    ];
    for (field, edit) in nulls {
        let mut case = example_case();
        edit(&mut case);
        let file = env.write_case("null.json", &case);
        for emit in [true, false] {
            let mut command = note_command(&env.data_dir, &env.project_dir, PROJECT_A, "off");
            command.arg("note").arg(&file);
            if emit {
                command.arg("--emit");
            }
            let output = failed_output(command, field);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("null"),
                "{field} (emit={emit}) must be rejected as null: {stderr}"
            );
        }
    }
    assert!(!env.data_dir.exists());
}

#[test]
fn note_replays_only_the_same_submission_and_validates_shared_id() {
    let env = CliEnv::new();
    let file = env.write_case("case.json", &example_case());

    // Without a shared ID, identical canonical content replays.
    let first = env.note(PROJECT_A, &file, &[]);
    assert_eq!(first["replay"], false);
    let again = env.note(PROJECT_A, &file, &[]);
    assert_eq!(again["replay"], true);
    assert_eq!(again["problem_id"], first["problem_id"]);
    assert_eq!(again["lesson_id"], first["lesson_id"]);

    // `failed`, `evidence`, and `visibility` are excluded from the content replay key.
    let mut loose = example_case();
    loose["failed"] = json!(["a different dead end"]);
    loose["evidence"] = json!([]);
    loose["visibility"] = json!("project");
    let loose_file = env.write_case("loose.json", &loose);
    let replay = env.note(PROJECT_A, &loose_file, &[]);
    assert_eq!(replay["replay"], true);
    assert_eq!(replay["lesson_id"], first["lesson_id"]);

    // Any change to problem, symptoms, fix, check, or applies_when creates a new case.
    let edits: [(&str, CaseEdit); 7] = [
        ("problem", |c| c["problem"] = json!("uv cache is missing")),
        ("symptoms", |c| {
            c["symptoms"] = json!(["uv", "cache", "locked"])
        }),
        ("fix", |c| c["fix"] = json!("set UV_CACHE_DIR to /tmp/uv")),
        ("check result", |c| {
            c["check"]["result"] = json!("uv sync passed")
        }),
        ("check command", |c| {
            c["check"]["command"] = json!("uv sync")
        }),
        ("applies_when value", |c| {
            c["applies_when"]["sandbox"] = json!("none")
        }),
        ("applies_when key", |c| {
            c["applies_when"]["os"] = json!("linux")
        }),
    ];
    for (label, edit) in edits {
        let mut changed = example_case();
        edit(&mut changed);
        let changed_file = env.write_case("changed.json", &changed);
        let outcome = env.note(PROJECT_A, &changed_file, &[]);
        assert_eq!(outcome["replay"], false, "{label} must make a new case");
        assert_ne!(outcome["problem_id"], first["problem_id"], "{label}");
    }

    // With a shared ID: records agentdash:<id> provenance, replays safely without extra events,
    // differentiates distinct shared IDs, and rejects malformed IDs.
    let by_id = env.note(PROJECT_A, &file, &["--shared-id", "EXP-17"]);
    assert_eq!(by_id["replay"], false);
    assert_ne!(by_id["problem_id"], first["problem_id"]);
    let by_id_again = env.note(PROJECT_A, &file, &["--shared-id", "EXP-17"]);
    assert_eq!(by_id_again["replay"], true);
    assert_eq!(by_id_again["problem_id"], by_id["problem_id"]);
    assert_eq!(by_id_again["lesson_id"], by_id["lesson_id"]);

    let (case, _) = successful_json(
        env.get(PROJECT_A, by_id["problem_id"].as_str().unwrap()),
        "get replayed shared-id case",
    );
    assert_eq!(case["problem"]["provenance"]["uri"], "agentdash:EXP-17");
    assert_eq!(
        case["current_lessons"][0]["provenance"]["uri"],
        "agentdash:EXP-17"
    );
    assert_eq!(case["events"].as_array().unwrap().len(), 5);

    let other_id = env.note(PROJECT_A, &file, &["--shared-id", "EXP-18"]);
    assert_eq!(other_id["replay"], false);
    assert_ne!(other_id["problem_id"], by_id["problem_id"]);

    let mut bad_id = note_command(&env.data_dir, &env.project_dir, PROJECT_A, "off");
    bad_id
        .arg("note")
        .arg(&file)
        .args(["--shared-id", "has space"]);
    failed_output(bad_id, "reject malformed shared ID");

    // Another project never replays this project's case.
    let elsewhere = env.note(PROJECT_B, &file, &[]);
    assert_eq!(elsewhere["replay"], false);
}

#[test]
fn note_with_a_receipt_attaches_an_executed_lesson_and_without_one_downgrades() {
    let env = CliEnv::with_scope();
    let data_dir = &env.data_dir;
    let project_dir = &env.project_dir;
    let checker = env.temp.path().join("checker");
    write_executable(&checker, "#!/bin/sh\nexit 0\n");
    let evidence = project_dir.join("evidence.txt");
    std::fs::write(&evidence, "stable\n").unwrap();

    let (_worker, _) = start_worker(data_dir, project_dir);
    let problem = record_problem(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        "cargo registry is read-only",
        &["cargo", "registry", "read-only"],
    );
    let problem_id = artifact_id(&problem).to_string();
    let attempt = record_attempt(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        &problem_id,
        None,
        "set CARGO_HOME to a writable directory",
    );
    let (check, _) = run_check(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        artifact_id(&attempt),
        &[&evidence],
        5,
        &checker,
        &[],
    );
    assert_eq!(check["status"], "passed");
    let receipt_id = artifact_id(&check).to_string();

    let run_req_note = |file: &Path, extra: &[&str], label: &str| {
        let mut cmd = experience_command(data_dir, project_dir, THREAD_ORIGIN, "required");
        cmd.arg("note").arg(file).args(extra);
        successful_json(cmd, label).0
    };

    let executed = json!({
        "problem": "cargo registry is read-only",
        "symptoms": ["cargo", "registry", "read-only"],
        "fix": "set CARGO_HOME to a writable directory",
        "check": {"method": "executed", "result": "cargo check passed", "receipt_id": receipt_id},
        "applies_when": {"tool": "cargo"},
        "visibility": "project"
    });
    let file = env.write_case("executed.json", &executed);
    let note = run_req_note(&file, &[], "note with receipt");
    assert_eq!(note["evidence"], "executed");
    assert_eq!(note["problem_id"], problem_id);
    assert_eq!(note["check_id"], receipt_id);

    let mut find_cmd = experience_command(data_dir, project_dir, THREAD_ORIGIN, "required");
    find_cmd.args(["find", "cargo registry read-only", "--tool", "cargo"]);
    let (found, _) = successful_json(find_cmd, "find executed lesson");
    assert_eq!(found["lessons"][0]["evidence"], "executed");

    let replayed = run_req_note(&file, &[], "replay note with receipt");
    assert_eq!(replayed["replay"], true);
    assert_eq!(replayed["lesson_id"], note["lesson_id"]);

    let mut other_guidance = executed.clone();
    other_guidance["fix"] = json!("set CARGO_HOME and CARGO_TARGET_DIR to writable directories");
    let other_file = env.write_case("other-guidance.json", &other_guidance);
    let other = run_req_note(&other_file, &[], "note with other guidance");
    assert_eq!(other["replay"], false);
    assert_eq!(other["problem_id"], problem_id);
    assert_ne!(other["lesson_id"], note["lesson_id"]);

    for (expected_replay, label) in [(false, "first use of EXP-9"), (true, "second use of EXP-9")] {
        let by_id = run_req_note(&file, &["--shared-id", "EXP-9"], label);
        assert_eq!(by_id["replay"], expected_replay, "{label}");
        assert_ne!(by_id["lesson_id"], note["lesson_id"], "{label}");
    }

    let second_attempt = record_attempt(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        &problem_id,
        Some(artifact_id(&attempt)),
        "set CARGO_HOME for every build",
    );
    let (second_check, _) = run_check(
        data_dir,
        project_dir,
        THREAD_ORIGIN,
        artifact_id(&second_attempt),
        &[&evidence],
        5,
        &checker,
        &[],
    );
    assert_eq!(second_check["status"], "passed");
    let mut other_receipt = executed.clone();
    other_receipt["check"]["receipt_id"] = json!(artifact_id(&second_check));
    let other_receipt_file = env.write_case("other-receipt.json", &other_receipt);
    let other_rec = run_req_note(&other_receipt_file, &[], "note with another receipt");
    assert_eq!(other_rec["replay"], false);
    assert_eq!(other_rec["check_id"], artifact_id(&second_check));

    // A receipt identifies the check, but a keyed write also binds the
    // submitted check result, which the receipt itself does not contain.
    let key = ["--event-id", "receipt-note"];
    let keyed = run_req_note(&file, &key, "keyed note with receipt");
    let retry = run_req_note(&file, &key, "retry keyed note with receipt");
    assert_eq!(retry["lesson_id"], keyed["lesson_id"]);
    assert_eq!(retry["rows_written"], 0);
    let mut changed = executed.clone();
    changed["check"]["result"] = json!("cargo build passed");
    let changed_file = env.write_case("changed-result.json", &changed);
    for conflict in [changed_file, other_receipt_file] {
        let mut cmd = experience_command(data_dir, project_dir, THREAD_ORIGIN, "required");
        cmd.arg("note").arg(conflict).args(key);
        assert_event_id_conflict(cmd);
    }

    for bad in ["missing-receipt", problem_id.as_str()] {
        let mut broken = executed.clone();
        broken["check"]["receipt_id"] = json!(bad);
        let broken_file = env.write_case("broken.json", &broken);
        let mut cmd = experience_command(data_dir, project_dir, THREAD_ORIGIN, "required");
        cmd.arg("note").arg(&broken_file);
        failed_output(cmd, "reject unusable receipt");
    }

    let mut unverified = executed.clone();
    unverified["check"]
        .as_object_mut()
        .unwrap()
        .remove("receipt_id");
    unverified["problem"] = json!("cargo index lock is stale");
    unverified["symptoms"] = json!(["cargo", "index", "lock"]);
    let unverified_file = env.write_case("unverified.json", &unverified);
    let downgraded = run_req_note(&unverified_file, &[], "note executed without receipt");
    assert_eq!(downgraded["evidence"], "observed");

    let mut retire = experience_command(data_dir, project_dir, THREAD_ORIGIN, "required");
    retire.args(["retire", &problem_id, "--reason", "obsolete"]);
    successful_output(retire, "retire receipt's problem");
    let before = store_counts(data_dir);
    let retired = run_req_note(&file, &key, "retry receipt on a retired case");
    assert_eq!(retired["lesson_id"], keyed["lesson_id"]);
    assert_eq!(retired["replay"], true);
    assert_eq!(store_counts(data_dir), before);
}

#[test]
fn find_includes_shared_lessons_by_default_and_get_follows_them() {
    let env = CliEnv::new();
    let shared_file = env.write_case("shared.json", &example_case());
    let mut private_case = example_case();
    private_case["problem"] = json!("conda solver stalls on the login node");
    private_case["symptoms"] = json!(["conda", "solver", "stalls"]);
    private_case["applies_when"] = json!({"tool": "uv"});
    private_case["visibility"] = json!("project");
    let private_file = env.write_case("private.json", &private_case);

    let shared = env.note(PROJECT_A, &shared_file, &[]);
    let private = env.note(PROJECT_A, &private_file, &[]);

    let found = env.find(PROJECT_B, "uv cache read-only", &[]);
    assert_eq!(found["status"], "matches", "{found}");
    assert_eq!(
        found["lessons"][0]["artifact"]["artifact_id"],
        shared["lesson_id"]
    );

    let restricted = env.find(PROJECT_B, "uv cache read-only", &["--project-only"]);
    assert_eq!(restricted["status"], "abstain");
    assert_eq!(restricted["reason"]["reason"], "no_match");

    let own = env.find(PROJECT_A, "uv cache read-only", &["--project-only"]);
    assert_eq!(own["status"], "matches");

    let hidden = env.find(PROJECT_B, "conda solver stalls", &[]);
    assert_eq!(hidden["status"], "abstain", "{hidden}");

    let (case, _) = successful_json(
        env.get(PROJECT_B, shared["problem_id"].as_str().unwrap()),
        "get shared case from another project",
    );
    assert_eq!(case["problem"]["project_id"], PROJECT_A);
    let refused = failed_output(
        env.get(PROJECT_B, private["problem_id"].as_str().unwrap()),
        "get private case from another project",
    );
    assert!(String::from_utf8_lossy(&refused.stderr).contains("another project"));
    successful_json(
        env.get(PROJECT_A, private["problem_id"].as_str().unwrap()),
        "get private case in its own project",
    );
}

#[test]
fn get_from_another_project_hides_project_only_lessons() {
    let env = CliEnv::new();
    let file = env.write_case("shared.json", &example_case());
    let noted = env.note(PROJECT_A, &file, &[]);
    let problem_id = noted["problem_id"].as_str().unwrap();

    let secret = "PRIVATE-GUIDANCE-FOR-PROJECT-A-ONLY";
    let mut record = note_command(&env.data_dir, &env.project_dir, PROJECT_A, "off");
    record.args(["record", "--json"]).arg(
        json!({"event": {
            "kind": "lesson",
            "problem_id": problem_id,
            "supporting_check_id": noted["check_id"],
            "guidance": secret,
            "symptom_terms": ["uv", "cache"],
            "visibility": "project",
            "evidence": "observed"
        }})
        .to_string(),
    );
    successful_json(record, "record a project-only lesson");

    let (own, own_text) =
        successful_json(env.get(PROJECT_A, problem_id), "get in the owner project");
    assert!(own_text.contains(secret));
    assert_eq!(own["current_lessons"].as_array().unwrap().len(), 2);

    let (other, other_text) =
        successful_json(env.get(PROJECT_B, problem_id), "get from another project");
    assert!(
        !other_text.contains(secret),
        "project-only guidance leaked to another project:\n{other_text}"
    );
    assert!(other_text.contains("set UV_CACHE_DIR to a turn-local directory"));
    let lessons = other["current_lessons"].as_array().unwrap();
    assert_eq!(lessons.len(), 1);
    assert_eq!(lessons[0]["experience"]["visibility"], "shared");
    assert_eq!(other["resolution_state"], "resolved");
    assert_eq!(event_kinds(&other), FULL_KINDS);

    let mut merged = example_case();
    merged.as_object_mut().unwrap().remove("visibility");
    let result = env.evolve(PROJECT_A, problem_id, &merged);
    assert_eq!(result["superseded_lesson_ids"].as_array().unwrap().len(), 2);
    failed_output(
        env.get(PROJECT_B, problem_id),
        "merged private and shared heads",
    );
}

#[test]
fn compact_and_full_notes_row_counts_replay_find_and_correction() {
    // 1. Full note writes 5 rows / 5 artifacts; compact replay with same shared-id is a no-op.
    let full_env = CliEnv::new();
    let full_file = full_env.write_case("case.json", &example_case());
    let full = full_env.note(PROJECT_A, &full_file, &["--shared-id", "EXP-41"]);
    assert_eq!(store_counts(&full_env.data_dir), (5, 5));
    assert_eq!(full["rows_written"], 5);
    let compact_replay = full_env.note(
        PROJECT_A,
        &full_file,
        &["--compact", "--shared-id", "EXP-41"],
    );
    assert_eq!(compact_replay["replay"], true);
    assert_eq!(compact_replay["problem_id"], full["problem_id"]);
    assert_eq!(compact_replay["lesson_id"], full["lesson_id"]);
    assert_eq!(store_counts(&full_env.data_dir), (5, 5));

    // 2. Compact note writes 1 row / 5 artifacts, supports get/find, replays by id & content,
    //    and a correction supersedes it cleanly with 2 searchable rows.
    let env = CliEnv::new();
    let file = env.write_case("case.json", &example_case());
    let note = env.note(PROJECT_A, &file, &["--compact", "--shared-id", "EXP-40"]);
    assert_eq!(store_counts(&env.data_dir), (1, 5));
    assert_eq!(note["rows_written"], 1);
    assert_eq!(note["replay"], false);

    let problem_id = note["problem_id"].as_str().unwrap();
    let (case, _) = successful_json(env.get(PROJECT_A, problem_id), "get compact case");
    assert_eq!(case["resolution_state"], "resolved");
    assert_eq!(event_kinds(&case), FULL_KINDS);
    assert_eq!(case["current_lessons"][0]["artifact_id"], note["lesson_id"]);
    assert_eq!(
        case["events"][3]["experience"]["attempt_id"],
        case["events"][2]["artifact_id"]
    );
    assert_eq!(case["problem"]["provenance"]["uri"], "agentdash:EXP-40");
    assert_eq!(
        case["current_lessons"][0]["provenance"]["uri"],
        "agentdash:EXP-40"
    );

    let found = env.find(PROJECT_A, "uv cache read-only", &[]);
    assert_eq!(found["status"], "matches", "{found}");
    assert_eq!(
        found["lessons"][0]["artifact"]["artifact_id"],
        note["lesson_id"]
    );
    assert_eq!(
        found["lessons"][0]["artifact"]["experience"]["guidance"],
        "set UV_CACHE_DIR to a turn-local directory"
    );

    // Compact replay by shared ID and by content.
    let by_id_again = env.note(PROJECT_A, &file, &["--compact", "--shared-id", "EXP-40"]);
    assert_eq!(by_id_again["replay"], true);
    assert_eq!(by_id_again["rows_written"], 0);
    assert_eq!(by_id_again["problem_id"], note["problem_id"]);
    assert_eq!(by_id_again["lesson_id"], note["lesson_id"]);
    assert_eq!(store_counts(&env.data_dir), (1, 5));

    let by_content = env.note(PROJECT_B, &file, &["--compact"]);
    assert_eq!(by_content["replay"], false);
    let by_content_again = env.note(PROJECT_B, &file, &["--compact"]);
    assert_eq!(by_content_again["replay"], true);
    assert_eq!(by_content_again["lesson_id"], by_content["lesson_id"]);
    assert_eq!(store_counts(&env.data_dir), (2, 10));

    // Correction of a compact lesson in a fresh store leaves 2 searchable rows and 6 artifacts.
    let corr_env = CliEnv::new();
    let corr_file = corr_env.write_case("case.json", &example_case());
    let corr_note = corr_env.note(PROJECT_A, &corr_file, &["--compact"]);
    let mut cmd = note_command(&corr_env.data_dir, &corr_env.project_dir, PROJECT_A, "off");
    cmd.args(["record", "--json"]).arg(
        json!({"event": {
            "kind": "correction",
            "problem_id": corr_note["problem_id"],
            "supersedes_id": corr_note["lesson_id"],
            "replacement": {
                "problem_id": corr_note["problem_id"],
                "supporting_check_id": corr_note["check_id"],
                "guidance": "set UV_CACHE_DIR to /tmp/uv-cache",
                "symptom_terms": ["uv", "cache", "read-only"],
                "applicability": {"tool": "uv"},
                "visibility": "shared",
                "evidence": "observed"
            }
        }})
        .to_string(),
    );
    let correction = successful_json(cmd, "correct a compact lesson").0;
    assert_eq!(store_counts(&corr_env.data_dir), (2, 6));
    let found = corr_env.find(PROJECT_A, "uv cache read-only", &[]);
    assert_eq!(found["status"], "matches", "{found}");
    assert_eq!(found["lessons"].as_array().unwrap().len(), 1);
    assert_eq!(
        found["lessons"][0]["artifact"]["artifact_id"],
        correction["artifact_id"]
    );
    let (corr_case, _) = successful_json(
        corr_env.get(PROJECT_A, corr_note["problem_id"].as_str().unwrap()),
        "get corrected compact case",
    );
    assert_eq!(corr_case["current_lessons"].as_array().unwrap().len(), 1);
    assert_eq!(
        corr_case["current_lessons"][0]["artifact_id"],
        correction["artifact_id"]
    );
}

#[test]
fn find_machine_filtering_and_bm25_threshold_behavior() {
    // 1. Remote-machine lesson is returned without --machine with caveat, filtered with --strict/--machine.
    let env = CliEnv::new();
    let mut remote = example_case();
    remote["applies_when"] = json!({"machine": "some-other-machine"});
    let remote_file = env.write_case("remote.json", &remote);
    let note = env.note(PROJECT_A, &remote_file, &[]);

    let find = |extra: &[&str]| {
        let mut cmd = env.experience(PROJECT_B, &["find", "uv cache"]);
        cmd.args(extra);
        successful_json(cmd, "experience find").0
    };
    let found = find(&[]);
    assert_eq!(found["status"], "matches", "{found}");
    assert_eq!(
        found["lessons"][0]["artifact"]["artifact_id"],
        note["lesson_id"]
    );
    assert_eq!(
        found["lessons"][0]["unverified_conditions"],
        json!(["machine"])
    );
    assert_eq!(find(&["--strict"])["reason"]["reason"], "no_match");
    assert_eq!(
        find(&["--machine", "a-third-machine"])["reason"]["reason"],
        "no_match"
    );
    let exact = find(&["--machine", "some-other-machine", "--strict"]);
    assert_eq!(exact["status"], "matches", "{exact}");
    assert!(exact["lessons"][0].get("unverified_conditions").is_none());

    // 2. bm25-only raw scores never match without a shared word.
    let bm25_env = CliEnv::new();
    let file = bm25_env.write_case("case.json", &example_case());
    bm25_env.note(PROJECT_A, &file, &[]);
    let (abstain, _) = successful_json(
        bm25_env.experience(PROJECT_A, &["find", "experience_lesson"]),
        "experience find",
    );
    assert_eq!(abstain["status"], "abstain", "{abstain}");
    assert_eq!(abstain["reason"]["reason"], "no_match");
}

#[test]
fn outcome_retire_and_reflect_work_through_the_cli() {
    let env = CliEnv::new();
    let file = env.write_case("case.json", &example_case());
    let note = env.note(PROJECT_A, &file, &["--shared-id", "EXP-17"]);
    let problem_id = note["problem_id"].as_str().unwrap();
    let run = |project: &str, args: &[&str]| {
        successful_json(env.experience(project, args), "experience command").0
    };

    for args in [
        vec!["outcome", problem_id],
        vec!["outcome", problem_id, "--helped", "--failed"],
    ] {
        failed_output(
            env.experience(PROJECT_A, &args),
            "outcome with a wrong number of result flags",
        );
    }
    run(PROJECT_A, &["outcome", problem_id, "--helped"]);
    run(
        PROJECT_B,
        &[
            "outcome",
            problem_id,
            "--helped",
            "--note",
            "worked on fw13",
        ],
    );
    run(PROJECT_A, &["outcome", problem_id, "--not-applicable"]);
    let outcome = run(PROJECT_A, &["outcome", problem_id, "--failed"]);
    assert_eq!(outcome["outcome"], "failed");
    assert_eq!(outcome["lesson_id"], note["lesson_id"]);
    assert_eq!(
        outcome["outcomes"],
        json!({"helped": 2, "failed": 1, "not_applicable": 1})
    );

    let reflection = run(PROJECT_A, &["reflect", "--min-helped", "2"]);
    assert_eq!(reflection["active_count"], 1, "{reflection}");
    assert_eq!(reflection["retired_count"], 0);
    assert_eq!(reflection["unverified_observed_count"], 1);
    assert_eq!(reflection["zero_reuse_count"], 0);
    assert_eq!(
        reflection["promote_candidates"][0]["problem_id"],
        problem_id
    );
    assert_eq!(reflection["promote_candidates"][0]["shared_id"], "EXP-17");
    assert_eq!(reflection["failing_cases"][0]["outcomes"]["failed"], 1);
    assert_eq!(
        run(PROJECT_A, &["reflect"])["promote_candidates"],
        json!([])
    );

    let text = |args: &[&str]| {
        let output = successful_output(env.experience(PROJECT_A, args), "human output");
        String::from_utf8(output.stdout).unwrap()
    };
    let human = text(&["find", "uv cache read-only", "--human"]);
    assert_eq!(
        human,
        format!(
            "1. set UV_CACHE_DIR to a turn-local directory\n   \
             problem: uv cache is read-only in the Codex sandbox\n   \
             avoid: retry with the default cache\n   \
             case: {problem_id} (shared EXP-17)\n   \
             when: uv, cache, read-only, os error 30\n   \
             applies to: tool uv\n   \
             unverified: tool (pass --tool to check)\n   \
             evidence: observed; helped 2, failed 1, not applicable 1\n   \
             match: words 10, search score 0.02\n"
        )
    );
    assert_eq!(
        text(&["find", "kernel panic", "--human"]),
        "No lesson matches.\n"
    );
    let human = text(&["reflect", "--min-helped", "2", "--human"]);
    assert!(
        human.starts_with(
            "Cases: 1 active, 0 retired. Evidence: 0 executed, 1 observed. Never reused: 0.\n\n\
             Promote candidates:\n1. set UV_CACHE_DIR to a turn-local directory\n"
        ),
        "{human}"
    );
    assert!(
        human.contains("\nFailing cases:\n1. set UV_CACHE_DIR"),
        "{human}"
    );

    let retired = run(
        PROJECT_A,
        &[
            "retire",
            problem_id,
            "--reason",
            "uv fixed it",
            "--superseded-by",
            "EXP-18",
        ],
    );
    assert_eq!(retired["changed"], true);
    assert_eq!(retired["retired"]["superseded_by"], "EXP-18");
    let found = run(PROJECT_A, &["find", "uv cache read-only"]);
    assert_eq!(found["reason"]["reason"], "no_match", "{found}");
    let found = run(
        PROJECT_A,
        &["find", "uv cache read-only", "--include-retired"],
    );
    assert_eq!(found["lessons"][0]["retired"]["reason"], "uv fixed it");
    assert_eq!(found["lessons"][0]["shared_id"], "EXP-17");
    let reflection = run(PROJECT_A, &["reflect"]);
    assert_eq!(reflection["active_count"], 0);
    assert_eq!(reflection["retired_count"], 1);
    failed_output(
        env.experience(PROJECT_A, &["retire", problem_id]),
        "retire without a reason",
    );
}

#[test]
fn note_jsonl_stores_a_batch_in_one_run_and_reports_each_bad_line() {
    let env = CliEnv::new();
    let mut second = example_case();
    second["problem"] = json!("conda solver stalls on the login node");
    second["symptoms"] = json!(["conda", "solver", "stalls"]);
    let lines = [
        example_case().to_string(),
        json!({
            "case": second,
            "shared_id": "EXP-2",
            "project": PROJECT_B,
            "outcomes": {"helped": 4, "failed": 0, "not_applicable": 1},
            "retired": {"reason": "mamba is the default now"},
        })
        .to_string(),
        "not json".to_string(),
    ];
    let file = env.temp.path().join("cases.jsonl");
    std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    let ingest = |file: &str| {
        let mut command = env.experience(PROJECT_A, &["note", file, "--jsonl", "--compact"]);
        command.stdin(Stdio::piped());
        command
    };

    let (report, _) = successful_json(ingest(file.to_str().unwrap()), "note --jsonl");
    assert_eq!(report["processed"], 3, "{report}");
    assert_eq!(report["created"], 2);
    assert_eq!(report["failed"], 1);
    assert_eq!(report["errors"][0]["line"], 3);
    assert_eq!(store_counts(&env.data_dir).0, 2);

    let (found, _) = successful_json(
        env.experience(
            PROJECT_B,
            &[
                "find",
                "conda solver",
                "--project-only",
                "--include-retired",
            ],
        ),
        "find the synced case",
    );
    let hit = &found["lessons"][0];
    assert_eq!(hit["shared_id"], "EXP-2", "{found}");
    assert_eq!(hit["outcomes"]["helped"], 4);
    assert_eq!(hit["retired"]["reason"], "mamba is the default now");

    let mut child = ingest("-").stdout(Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all((lines.join("\n") + "\n").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["created"], 0, "{report}");
    assert_eq!(report["replayed"], 2);
    assert_eq!(store_counts(&env.data_dir).0, 2);

    let mut command = ingest(file.to_str().unwrap());
    command.args(["--shared-id", "EXP-9"]);
    failed_output(command, "note --jsonl with --shared-id");
}

#[test]
fn event_id_replays_the_original_note_and_evolution_after_later_corrections() {
    let env = CliEnv::new();
    let mut case = example_case();
    let original_file = env.write_case("case.json", &case);
    let key = ["--event-id", "run:1.A_b-0"];
    let original = env.note(PROJECT_A, &original_file, &key);
    assert_eq!(original["replayed"], false);
    let id = original["problem_id"].as_str().unwrap();
    let other = env.note(PROJECT_B, &original_file, &key);
    assert_ne!(original["problem_id"], other["problem_id"]);

    case["fix"] = json!("use a local cache");
    let file = env.write_case("new.json", &case);
    let evolve = || {
        let mut command = env.experience(PROJECT_A, &["evolve", id]);
        command.arg(&file).args(key);
        successful_json(command, "keyed evolve").0
    };
    let first = evolve();
    assert_eq!(first["replayed"], false);
    case["fix"] = json!("use a different directory");
    let last = env.evolve(PROJECT_A, id, &case);
    let before = store_counts(&env.data_dir);
    let note = env.note(PROJECT_A, &original_file, &key);
    assert_eq!(note["problem_id"], id);
    assert_eq!(note["lesson_id"], original["lesson_id"]);
    let retry = evolve();
    assert_eq!(retry["lesson_id"], first["lesson_id"]);
    assert_eq!(retry["check_id"], first["check_id"]);
    for result in [note, retry] {
        assert_eq!(result["replayed"], true);
        assert_eq!(result["replay"], true);
        assert_eq!(result["rows_written"], 0);
    }
    assert_eq!(store_counts(&env.data_dir), before);
    let history = successful_json(env.get(PROJECT_A, id), "get").0;
    assert_eq!(
        history["current_lessons"][0]["artifact_id"],
        last["lesson_id"]
    );
    successful_output(
        env.experience(PROJECT_A, &["retire", id, "--reason", "obsolete"]),
        "retire",
    );
    assert_ne!(env.note(PROJECT_A, &original_file, &key)["problem_id"], id);
}

fn assert_event_id_conflict(command: Command) {
    let output = failed_output(command, "conflicting replay");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("validation error: conflicting event_id replay"),
        "{error}"
    );
}

#[test]
fn event_id_note_rejects_changed_content_even_after_retirement() {
    let env = CliEnv::new();
    let mut case = example_case();
    let file = env.write_case("case.json", &case);
    let key = ["--event-id", "note-1"];
    let original = env.note(PROJECT_A, &file, &key);
    let id = original["problem_id"].as_str().unwrap();
    case["problem"] = json!("A different case in the same project");
    let changed = env.write_case("changed.json", &case);
    let check_conflict = || {
        let before = store_counts(&env.data_dir);
        let mut command = env.experience(PROJECT_A, &["note"]);
        command.arg(&changed).args(key);
        assert_event_id_conflict(command);
        assert_eq!(store_counts(&env.data_dir), before);
    };
    check_conflict();
    successful_output(
        env.experience(PROJECT_A, &["retire", id, "--reason", "obsolete"]),
        "retire",
    );
    check_conflict();
}

#[test]
fn event_id_note_cannot_replay_different_content_via_shared_id() {
    let env = CliEnv::new();
    let mut case = example_case();
    let file = env.write_case("case.json", &case);
    let original = env.note(PROJECT_A, &file, &["--shared-id", "EXP-17"]);
    let key = ["--shared-id", "EXP-17", "--event-id", "retry"];
    let before = store_counts(&env.data_dir);
    assert_eq!(
        env.note(PROJECT_A, &file, &key)["lesson_id"],
        original["lesson_id"]
    );
    case["fix"] = json!("different fix");
    let mut command = env.experience(PROJECT_A, &["note"]);
    command.arg(env.write_case("changed.json", &case)).args(key);
    assert_event_id_conflict(command);
    assert_eq!(store_counts(&env.data_dir), before);
}

#[test]
fn event_id_evolve_checks_the_original_inherited_visibility_and_shared_id() {
    let env = CliEnv::new();
    let mut case = example_case();
    case["visibility"] = json!("project");
    let file = env.write_case("private.json", &case);
    let note = env.note(PROJECT_A, &file, &["--shared-id", "EXP-17"]);
    let id = note["problem_id"].as_str().unwrap();
    let evolve = |payload: &Value| {
        let file = env.write_case("replacement.json", payload);
        let mut command = env.experience(PROJECT_A, &["evolve", id]);
        command.arg(file).args(["--event-id", "evolve-1"]);
        command
    };
    case.as_object_mut().unwrap().remove("visibility");
    case["fix"] = json!("Use a local cache");
    let first = successful_json(evolve(&case), "inherit project visibility").0;
    let mut shared = case.clone();
    shared["visibility"] = json!("shared");
    env.evolve(PROJECT_A, id, &shared);
    let before = store_counts(&env.data_dir);
    let retry = successful_json(evolve(&case), "replay private version").0;
    assert_eq!(retry["lesson_id"], first["lesson_id"]);
    assert_eq!(retry["replay"], true);
    assert_eq!(retry["rows_written"], 0);
    assert_event_id_conflict(evolve(&shared));
    let mut changed_id = evolve(&case);
    changed_id.args(["--shared-id", "EXP-18"]);
    assert_event_id_conflict(changed_id);
    case["check"]["command"] = json!("uv sync");
    assert_event_id_conflict(evolve(&case));
    assert_eq!(store_counts(&env.data_dir), before);
}

#[test]
fn event_id_validation_rejects_bad_keys_before_writing() {
    let env = CliEnv::new();
    let file = env.write_case("case.json", &example_case());
    let path = file.to_str().unwrap();
    let note = env.note(PROJECT_A, &file, &["--event-id", &"x".repeat(128)]);
    let id = note["problem_id"].as_str().unwrap();
    let before = store_counts(&env.data_dir);
    for bad in ["", "a b", "é", "a/b", &"x".repeat(129)] {
        for args in [
            vec!["note", path],
            vec!["evolve", id, path],
            vec!["outcome", id, "--helped"],
        ] {
            let mut command = env.experience(PROJECT_A, &args);
            command.args(["--event-id", bad]);
            let error = failed_output(command, "invalid event_id");
            assert!(String::from_utf8_lossy(&error.stderr).contains("event_id"));
        }
    }
    assert_eq!(store_counts(&env.data_dir), before);
}

#[test]
fn event_id_outcomes_bind_to_history_reject_conflicts_and_keep_counterexamples() {
    let env = CliEnv::new();
    let mut case = example_case();
    case["visibility"] = json!("project");
    let note = env.note(PROJECT_A, &env.write_case("case.json", &case), &[]);
    let id = note["problem_id"].as_str().unwrap();
    let old = note["lesson_id"].as_str().unwrap();
    let run = |args: &[&str]| successful_json(env.experience(PROJECT_A, args), "experience").0;
    let report = [
        "outcome",
        id,
        "--failed",
        "--note",
        "disk full",
        "--case-key",
        "case1",
        "--event-id",
        "retry",
    ];
    assert_eq!(run(&report)["replayed"], false);
    case["fix"] = json!("choose a larger disk");
    let evolved = env.evolve(PROJECT_A, id, &case);
    let new = evolved["lesson_id"].as_str().unwrap();
    let before = store_counts(&env.data_dir);
    let retry = run(&report);
    assert_eq!(retry["replayed"], true);
    assert_eq!(retry["lesson_id"], old);
    assert_eq!(retry["outcomes"]["failed"], 1);
    let mut explicit = report.to_vec();
    explicit.extend(["--lesson-id", old]);
    assert_eq!(run(&explicit)["replayed"], true);
    for (index, change) in [(2, "--helped"), (4, "different"), (6, "case2"), (10, new)] {
        let mut conflict = explicit.clone();
        conflict[index] = change;
        let output = failed_output(env.experience(PROJECT_A, &conflict), "conflicting replay");
        assert!(String::from_utf8_lossy(&output.stderr).contains("conflicting event_id replay"));
    }
    for invalid in [id, "nonexistent", note["check_id"].as_str().unwrap()] {
        failed_output(
            env.experience(
                PROJECT_A,
                &["outcome", id, "--helped", "--lesson-id", invalid],
            ),
            "invalid lesson",
        );
    }
    assert_eq!(store_counts(&env.data_dir), before);
    run(&[
        "outcome",
        id,
        "--helped",
        "--lesson-id",
        old,
        "--case-key",
        "other",
    ]);
    let skipped = [
        "outcome",
        id,
        "--not-applicable",
        "--event-id",
        "skip",
        "--case-key",
        "another",
    ];
    run(&skipped);
    assert_eq!(run(&skipped)["outcomes"]["not_applicable"], 1);
    run(&[
        "outcome",
        id,
        "--helped",
        "--lesson-id",
        new,
        "--case-key",
        "case1",
    ]);
    let history = run(&["get", id]);
    assert_eq!(
        history["outcomes"],
        json!({"helped":2,"failed":1,"not_applicable":1})
    );
    let events = history["events"].as_array().unwrap();
    let failure = events
        .iter()
        .find(|e| e["experience"]["event_id"] == "retry")
        .unwrap();
    assert_eq!(failure["experience"]["note"], "disk full");
    assert_eq!(failure["experience"]["case_key"], "case1");
    assert_eq!(failure["experience"]["lesson_id"], old);
    let review = run(&["reflect", "--min-helped", "1"]);
    let candidate = &review["promote_candidates"][0];
    assert_eq!(
        candidate["outcomes"],
        json!({"helped":1,"failed":0,"not_applicable":1})
    );
    assert_eq!(candidate["distinct_helped_cases"], 1);
    failed_output(
        env.experience(PROJECT_A, &["promote", id]),
        "no pooling across versions",
    );
    run(&["outcome", id, "--helped", "--case-key", "other"]);
    assert_eq!(run(&["promote", id])["lesson_id"], new);
    let hit = &env.find(PROJECT_B, "uv", &[])["lessons"][0];
    assert_eq!(hit["visibility"], "shared");
    assert_eq!(
        hit["artifact"]["experience"]["replacement"]["visibility"],
        "shared"
    );
    assert_eq!(hit["outcomes"]["helped"], 2);
}

#[test]
fn event_id_identical_evolution_cannot_overwrite_a_later_correction_on_retry() {
    let env = CliEnv::new();
    let mut case = example_case();
    let file = env.write_case("same.json", &case);
    let original = env.note(PROJECT_A, &file, &[]);
    let id = original["problem_id"].as_str().unwrap();
    let submit = || {
        successful_json(
            env.experience(
                PROJECT_A,
                &["evolve", id, file.to_str().unwrap(), "--event-id", "update"],
            ),
            "evolve",
        )
        .0
    };
    let first = submit();
    case["fix"] = json!("use an external directory");
    let newer = env.evolve(PROJECT_A, id, &case);
    let retry = submit();
    assert_eq!(retry["replayed"], true);
    assert_eq!(retry["lesson_id"], first["lesson_id"]);
    assert_eq!(
        env.find(PROJECT_A, "uv", &[])["lessons"][0]["lesson_id"],
        newer["lesson_id"]
    );
}

#[test]
fn event_id_warm_promotion_uses_independent_cases_and_invalidates_cross_project_recall() {
    let env = CliEnv::new();
    let mut case = example_case();
    case["visibility"] = json!("project");
    let note = env.note(
        PROJECT_A,
        &env.write_case("case.json", &case),
        &["--shared-id", "EXP-19"],
    );
    let id = note["problem_id"].as_str().unwrap();
    let (_guard, pid) = start_worker(&env.data_dir, &env.project_dir);
    let command = |project: &str, args: &[&str]| {
        let mut cmd = note_command(&env.data_dir, &env.project_dir, project, "required");
        cmd.args(args);
        cmd
    };
    let run = |project: &str, args: &[&str]| successful_json(command(project, args), "warm").0;
    let find = || run(PROJECT_B, &["find", "uv"]);
    assert_eq!(find()["status"], "abstain");
    let local = run(PROJECT_A, &["find", "uv"]);
    assert_eq!(local["lessons"][0]["visibility"], "project");
    assert_eq!(local["lessons"][0]["lesson_id"], note["lesson_id"]);
    let report = [
        "outcome",
        id,
        "--helped",
        "--case-key",
        "one",
        "--event-id",
        "1",
    ];
    assert_eq!(run(PROJECT_A, &report)["replayed"], false);
    let retry = run(PROJECT_A, &report);
    assert_eq!(retry["replayed"], true);
    assert_eq!(retry["outcomes"]["helped"], 1);
    run(PROJECT_A, &["outcome", id, "--helped", "--case-key", "one"]);
    run(PROJECT_A, &["outcome", id, "--helped"]);
    failed_output(
        command(PROJECT_A, &["promote", id]),
        "only one independent case",
    );
    assert_eq!(find()["status"], "abstain");
    run(PROJECT_A, &["outcome", id, "--helped", "--case-key", "two"]);
    for extra in [["--min-helped", "5"], ["--min-distinct-cases", "3"]] {
        failed_output(
            command(PROJECT_A, &["promote", id, extra[0], extra[1]]),
            "custom minimum",
        );
    }
    failed_output(command(PROJECT_B, &["promote", id]), "foreign promotion");
    let promoted = run(PROJECT_A, &["promote", id, "--reason", "checked twice"]);
    assert_eq!(promoted["distinct_helped_cases"], 2);
    assert_eq!(promoted["outcomes"]["helped"], 4);
    let hit = &find()["lessons"][0];
    assert_eq!(hit["visibility"], "shared");
    assert_eq!(hit["lesson_id"], note["lesson_id"]);
    assert_eq!(hit["shared_id"], "EXP-19");
    assert_eq!(hit["outcomes"]["helped"], 4);
    assert_eq!(
        run(PROJECT_B, &["get", id])["current_lessons"][0]["artifact_id"],
        note["lesson_id"]
    );
    assert_eq!(
        run(PROJECT_B, &["find", "uv", "--project-only"])["status"],
        "abstain"
    );
    let failure = [
        "outcome",
        id,
        "--failed",
        "--note",
        "unwritable",
        "--event-id",
        "lost",
    ];
    run(PROJECT_B, &failure);
    let demote = ["promote", id, "--demote", "--reason", "regression"];
    failed_output(command(PROJECT_B, &demote), "foreign demotion");
    failed_output(command(PROJECT_A, &demote[..3]), "missing reason");
    failed_output(
        command(PROJECT_A, &["promote", id, "--demote", "--reason", " "]),
        "blank reason",
    );
    assert_eq!(run(PROJECT_A, &demote)["visibility"], "project");
    assert_eq!(find()["status"], "abstain");
    failed_output(command(PROJECT_B, &["get", id]), "private after demotion");
    run(PROJECT_A, &["outcome", id, "--helped"]);
    let recovered = run(PROJECT_B, &failure);
    assert_eq!(recovered["replayed"], true);
    assert_eq!(
        recovered["outcomes"]["helped"], 4,
        "private updates must stay private"
    );
    failed_output(command("unrelated", &failure), "foreign private replay");
    failed_output(
        command(PROJECT_B, &report),
        "another project's private event",
    );
    failed_output(
        command(PROJECT_A, &["promote", id]),
        "failure blocks promotion",
    );
    let history = run(PROJECT_A, &["get", id]);
    assert_eq!(
        history["current_lessons"][0]["experience"]["visibility"],
        "project"
    );
    assert_eq!(history["outcomes"]["failed"], 1);
    for text in ["checked twice", "unwritable", "regression"] {
        assert!(history["events"].to_string().contains(text));
    }
    assert_eq!(worker_pid(&env.data_dir, &env.project_dir), pid);
}

#[test]
fn event_id_operations_survive_transfer_and_promotion_respects_retirement() {
    let env = CliEnv::new();
    let mut case = example_case();
    case["visibility"] = json!("project");
    let host = Command::new("hostname").output().unwrap();
    case["applies_when"]["machine"] = json!(String::from_utf8(host.stdout).unwrap().trim());
    let file = env.write_case("case.json", &case);
    let note = env.note(PROJECT_A, &file, &[]);
    let id = note["problem_id"].as_str().unwrap();
    let call = |op: &str, mut data: Value| {
        data["tenant_id"] = json!(TENANT);
        data["project_id"] = json!(PROJECT_A);
        data["problem_id"] = json!(id);
        let mut command = base_command(&env.data_dir, &env.project_dir);
        command.args(["call", op, "--warm", "off", "--json", &data.to_string()]);
        command
    };
    let outcome = json!({"event_id":"reuse", "outcome":"helped", "case_key":"A"});
    successful_output(call("experience.outcome", outcome.clone()), "outcome");
    let options = json!({"min_helped":1,"min_distinct_cases":1});
    let promoted = successful_json(call("experience.promote", options.clone()), "promote").0;
    assert_eq!(promoted["visibility"], "shared");
    let digest = |env: &CliEnv| {
        let mut command = base_command(&env.data_dir, &env.project_dir);
        command
            .args([
                "memory-md",
                "--tenant-id",
                TENANT,
                "--project-id",
                PROJECT_B,
                "--project-dir",
            ])
            .arg(&env.project_dir)
            .args(["--output", "memory.md"]);
        successful_json(command, "memory-md").0["host_lessons"].clone()
    };
    let replica = CliEnv::new();
    let export = || successful_json(env.experience(PROJECT_A, &["export", id]), "export").0;
    let import = |bundle: &Value| {
        let mut cmd = replica.experience(PROJECT_A, &["import"]);
        cmd.arg(replica.write_case("bundle.json", bundle));
        cmd
    };
    let bundle = export();
    successful_output(import(&bundle), "import");
    assert_eq!(digest(&replica), 1);
    let replay = successful_json(
        replica.experience(
            PROJECT_A,
            &[
                "outcome",
                id,
                "--helped",
                "--event-id",
                "reuse",
                "--case-key",
                "A",
            ],
        ),
        "replay",
    )
    .0;
    assert_eq!(replay["replayed"], true);
    let mut invalid = bundle.clone();
    let events = invalid["artifacts"].as_array_mut().unwrap();
    let mut duplicate = events
        .iter()
        .find(|e| e["experience"]["kind"] == "outcome")
        .unwrap()
        .clone();
    duplicate["artifact_id"] = json!("duplicate");
    events.push(duplicate);
    failed_output(import(&invalid), "duplicate outcome in bundle");
    failed_output(
        call("experience.promote", json!({"demote":true})),
        "missing reason",
    );
    successful_output(
        call(
            "experience.promote",
            json!({"demote":true, "reason":"withdrawn"}),
        ),
        "demote",
    );
    successful_output(import(&export()), "import demotion");
    assert_eq!(digest(&replica), 0);
    assert_eq!(replica.find(PROJECT_B, "uv", &[])["status"], "abstain");
    successful_output(
        env.experience(PROJECT_A, &["retire", id, "--reason", "obsolete"]),
        "retire",
    );
    failed_output(call("experience.promote", options), "retired");
}
