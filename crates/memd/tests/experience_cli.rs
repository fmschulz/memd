#![cfg(unix)]

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TENANT: &str = "experience_cli_tenant";
const PROJECT: &str = "experience_cli_project";
const THREAD_ORIGIN: &str = "codex-thread-origin";
const THREAD_REPAIR: &str = "codex-thread-repair";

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

// These fixture helpers mirror the explicit check CLI without hiding its arguments.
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

// The builder mirrors the check CLI so each test controls every process input.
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

#[test]
fn repair_recall_privacy_timeout_and_transfer_work_through_cli() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let imported_project_dir = temp.path().join("imported-project");
    let data_dir = temp.path().join("primary-data");
    let imported_data_dir = temp.path().join("imported-data");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::create_dir_all(&imported_project_dir).unwrap();
    write_project_scope(&project_dir);
    write_project_scope(&imported_project_dir);

    let checker = temp.path().join("assert_repaired");
    write_executable(
        &checker,
        "#!/bin/sh\nsecret=$(cat \"$2\")\nprintf '%s' \"$secret\"\ngrep -qx 'repaired' \"$1\"\n",
    );
    let mutator = temp.path().join("mutate_source");
    write_executable(
        &mutator,
        "#!/bin/sh\nprintf 'changed-during-check\\n' >> \"$1\"\n",
    );
    let sleeper = temp.path().join("spawn_descendant");
    write_executable(
        &sleeper,
        "#!/bin/sh\nsleep 30 &\nprintf '%s\\n' \"$!\" > \"$1\"\nwait\n",
    );

    let target = project_dir.join("repair-target.txt");
    let secret_file = project_dir.join("check-input.txt");
    let synthetic_secret = "synthetic-secret-output-must-not-persist";
    std::fs::write(&target, "broken\n").unwrap();
    std::fs::write(&secret_file, synthetic_secret).unwrap();

    let (_worker, initial_worker_pid) = start_worker(&data_dir, &project_dir);

    let problem = record_problem(
        &data_dir,
        &project_dir,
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
        &data_dir,
        &project_dir,
        THREAD_ORIGIN,
        &problem_id,
        None,
        "Regenerate without fixing the source input",
    );
    let first_attempt_id = artifact_id(&first_attempt).to_string();
    let (failed_check, failed_check_stdout) = run_check(
        &data_dir,
        &project_dir,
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
        &data_dir,
        &project_dir,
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
        &data_dir,
        &project_dir,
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
        &data_dir,
        &project_dir,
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
        &data_dir,
        &project_dir,
        "generated checksum mismatch",
        "sim-machine",
        "1.0",
    );
    assert_eq!(matched["status"], "matches");
    assert_eq!(matched["lessons"][0]["artifact"]["artifact_id"], lesson_id);
    for abstention in [
        find_lesson(
            &data_dir,
            &project_dir,
            "generated checksum mismatch",
            "wrong-machine",
            "1.0",
        ),
        find_lesson(
            &data_dir,
            &project_dir,
            "generated checksum mismatch",
            "sim-machine",
            "2.0",
        ),
        find_lesson(
            &data_dir,
            &project_dir,
            "unrelated volcanic banana",
            "sim-machine",
            "1.0",
        ),
    ] {
        assert_eq!(abstention["status"], "abstain");
        assert_eq!(abstention["reason"]["reason"], "no_match");
    }

    let case = get_case(
        &data_dir,
        &project_dir,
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
        &data_dir,
        &project_dir,
        THREAD_REPAIR,
        "Reject lessons when source changes during verification",
        &["source", "changed", "verification"],
    );
    let changed_problem_id = artifact_id(&changed_problem).to_string();
    let changed_attempt = record_attempt(
        &data_dir,
        &project_dir,
        THREAD_REPAIR,
        &changed_problem_id,
        None,
        "Run a mutating verifier",
    );
    let changed_attempt_id = artifact_id(&changed_attempt).to_string();
    let (changed_check, _) = run_check(
        &data_dir,
        &project_dir,
        THREAD_REPAIR,
        &changed_attempt_id,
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
        experience_command(&data_dir, &project_dir, THREAD_REPAIR, "required");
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
        &data_dir,
        &project_dir,
        THREAD_REPAIR,
        "Bound verifier descendants on timeout",
        &["timeout", "descendant", "verifier"],
    );
    let timeout_problem_id = artifact_id(&timeout_problem).to_string();
    let timeout_attempt = record_attempt(
        &data_dir,
        &project_dir,
        THREAD_REPAIR,
        &timeout_problem_id,
        None,
        "Run a verifier that leaves a child process",
    );
    let timeout_pid_file = project_dir.join("timeout-child.pid");
    let timeout_started = Instant::now();
    let (timeout_check, _) = run_check(
        &data_dir,
        &project_dir,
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
    let descendant_pid = std::fs::read_to_string(&timeout_pid_file)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    assert!(wait_until_process_gone(
        descendant_pid,
        Duration::from_secs(3)
    ));

    let mut search_origin = client_command(&data_dir, &project_dir, THREAD_ORIGIN);
    search_origin.args([
        "search",
        "--warm",
        "required",
        "--tenant-id",
        TENANT,
        "--project-id",
        PROJECT,
        "--query",
        "checksum mismatch repair",
        "--k",
        "2",
        "--compact",
    ]);
    let (search_origin, _) = successful_json(search_origin, "search as origin thread");
    assert!(!search_origin["results"].as_array().unwrap().is_empty());
    let origin_episode = search_origin["retrieval_episode_id"].as_str().unwrap();

    let mut search_repair = client_command(&data_dir, &project_dir, THREAD_REPAIR);
    search_repair.args([
        "search",
        "--warm",
        "required",
        "--tenant-id",
        TENANT,
        "--project-id",
        PROJECT,
        "--query",
        "generated output source repair",
        "--k",
        "2",
        "--compact",
    ]);
    let (search_repair, _) = successful_json(search_repair, "search as repair thread");
    assert!(!search_repair["results"].as_array().unwrap().is_empty());
    let repair_episode = search_repair["retrieval_episode_id"].as_str().unwrap();

    let connection = Connection::open(data_dir.join("metadata.db")).unwrap();
    for (episode_id, expected_thread) in [
        (origin_episode, THREAD_ORIGIN),
        (repair_episode, THREAD_REPAIR),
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
    assert_eq!(worker_pid(&data_dir, &project_dir), initial_worker_pid);

    let bundle_path = temp.path().join("experience-bundle.json");
    let mut export = experience_command(&data_dir, &project_dir, "codex-thread-export", "required");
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

    println!(
        "EXPERIENCE_SIMULATION_RESULT={}",
        json!({
            "scenario": "repair_recall_privacy_timeout_transfer",
            "problem_count": 3,
            "attempt_count": 4,
            "check_count": 4,
            "supported_lesson_count": 1,
            "recall_match_count": 1,
            "recall_abstention_count": 3,
            "native_thread_count": 2,
            "timeout_seconds": 1,
            "exported_artifact_count": artifact_count,
            "imported_artifact_count": first_import["inserted_artifact_ids"].as_array().unwrap().len(),
            "replayed_artifact_count": replay["replayed_artifact_ids"].as_array().unwrap().len(),
        })
    );
}

#[test]
fn interrupted_and_invalid_checks_stop_before_leaking_side_effects() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    write_project_scope(&project_dir);

    let self_signal = temp.path().join("self_signal");
    write_executable(&self_signal, "#!/bin/sh\nkill -TERM $$\n");
    let marker_writer = temp.path().join("write_marker");
    write_executable(&marker_writer, "#!/bin/sh\nprintf 'ran\\n' > \"$1\"\n");
    let descendant_spawner = temp.path().join("interrupt_descendant");
    write_executable(
        &descendant_spawner,
        "#!/bin/sh\nsleep 30 &\nprintf '%s\\n' \"$!\" > \"$1\"\nwait\n",
    );
    let evidence = project_dir.join("evidence.txt");
    std::fs::write(&evidence, "stable\n").unwrap();

    let (_worker, _) = start_worker(&data_dir, &project_dir);
    let problem = record_problem(
        &data_dir,
        &project_dir,
        THREAD_ORIGIN,
        "Keep explicit checks bounded and scoped",
        &["check", "process", "scope"],
    );
    let problem_id = artifact_id(&problem).to_string();
    let first_attempt = record_attempt(
        &data_dir,
        &project_dir,
        THREAD_ORIGIN,
        &problem_id,
        None,
        "Run a checker that terminates by signal",
    );
    let first_attempt_id = artifact_id(&first_attempt).to_string();
    let (signaled_check, _) = run_check(
        &data_dir,
        &project_dir,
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
        &data_dir,
        &project_dir,
        THREAD_REPAIR,
        &problem_id,
        Some(&first_attempt_id),
        "Run a bounded checker",
    );
    let second_attempt_id = artifact_id(&second_attempt).to_string();

    let stale_marker = project_dir.join("stale-check-ran");
    let stale = check_command(
        &data_dir,
        &project_dir,
        THREAD_REPAIR,
        PROJECT,
        &first_attempt_id,
        &[&evidence],
        5,
        &marker_writer,
        &[&stale_marker],
    );
    failed_output(stale, "reject stale check before execution");
    assert!(!stale_marker.exists());

    let wrong_scope_marker = project_dir.join("wrong-scope-check-ran");
    let wrong_scope = check_command(
        &data_dir,
        &project_dir,
        THREAD_REPAIR,
        "different-project",
        &second_attempt_id,
        &[&evidence],
        5,
        &marker_writer,
        &[&wrong_scope_marker],
    );
    failed_output(wrong_scope, "reject wrong-scope check before execution");
    assert!(!wrong_scope_marker.exists());

    let descendant_pid_file = project_dir.join("interrupt-child.pid");
    let mut interrupted = check_command(
        &data_dir,
        &project_dir,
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
    let descendant_pid = std::fs::read_to_string(&descendant_pid_file)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    // SAFETY: `client.id()` is the positive PID of the child started above.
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

// ---------------------------------------------------------------------------
// `experience note`: one call from a case file to problem, attempts, check, lesson.
// ---------------------------------------------------------------------------

/// Change one part of the example case.
type CaseEdit = fn(&mut Value);

const PROJECT_A: &str = "note_project_a";
const PROJECT_B: &str = "note_project_b";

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

#[test]
fn note_records_an_observed_case_that_find_and_get_label() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());

    let note = note_case(&data_dir, &project_dir, PROJECT_A, &file, &[]);
    let problem_id = note["problem_id"].as_str().expect("problem_id").to_string();
    let lesson_id = note["lesson_id"].as_str().expect("lesson_id").to_string();
    assert_eq!(note["evidence"], "observed");
    assert_eq!(note["replay"], false);

    let found = find_in(
        &data_dir,
        &project_dir,
        PROJECT_A,
        "uv cache read-only",
        &[],
    );
    assert_eq!(found["status"], "matches", "{found}");
    let hit = &found["lessons"][0];
    assert_eq!(hit["evidence"], "observed");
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

    let (case, _) = successful_json(
        get_in(&data_dir, &project_dir, PROJECT_A, &problem_id),
        "experience get",
    );
    assert_eq!(case["resolution_state"], "resolved");
    assert_eq!(case["current_lessons"][0]["artifact_id"], lesson_id);
    let events = case["events"].as_array().unwrap();
    let kinds = events
        .iter()
        .map(|event| event["experience"]["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        ["problem", "attempt", "attempt", "observed_check", "lesson"]
    );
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
fn note_emit_validates_and_prints_the_case_without_opening_the_store() {
    let temp = tempfile::tempdir().unwrap();
    let work_dir = temp.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let data_dir = temp.path().join("never-created");
    let minimal = json!({
        "problem": "sstat rejects -M on Dori",
        "symptoms": ["sstat"],
        "fix": "use sacct",
        "check": {"method": "executed", "result": "sacct returned rows"}
    });
    let file = write_case(temp.path(), "minimal.json", &minimal);

    // No tenant, no project scope, no data dir: `--emit` needs none of them.
    let mut command = base_command(&data_dir, &work_dir);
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
    assert!(!data_dir.exists(), "--emit must not create the data dir");

    // `-` reads the case from stdin.
    let mut command = base_command(&data_dir, &work_dir);
    command
        .args(["experience", "note", "-", "--emit"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    std::io::Write::write_all(
        child.stdin.as_mut().unwrap(),
        example_case().to_string().as_bytes(),
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let from_stdin: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(from_stdin, example_case());
    assert!(!data_dir.exists());
}

#[test]
fn note_rejects_cases_that_break_the_contract() {
    let temp = tempfile::tempdir().unwrap();
    let work_dir = temp.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let data_dir = temp.path().join("never-created");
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
        let file = write_case(temp.path(), "bad.json", &case);
        let mut command = base_command(&data_dir, &work_dir);
        command
            .args(["experience", "note"])
            .arg(&file)
            .arg("--emit");
        let output = failed_output(command, label);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{label}: {stderr}");
    }

    // A body above 32 KiB with every field in range: pad with whitespace.
    let padded = temp.path().join("padded.json");
    let mut body = example_case().to_string();
    body.push_str(&" ".repeat(32 * 1024));
    std::fs::write(&padded, body).unwrap();
    let mut command = base_command(&data_dir, &work_dir);
    command
        .args(["experience", "note"])
        .arg(&padded)
        .arg("--emit");
    let output = failed_output(command, "body over 32 KiB");
    assert!(String::from_utf8_lossy(&output.stderr).contains("32 KiB"));
    assert!(!data_dir.exists());
}

#[test]
fn note_with_a_shared_id_records_provenance_and_replays_safely() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());

    let first = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--shared-id", "EXP-17"],
    );
    assert_eq!(first["replay"], false);
    let again = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--shared-id", "EXP-17"],
    );
    assert_eq!(again["replay"], true);
    assert_eq!(again["problem_id"], first["problem_id"]);
    assert_eq!(again["lesson_id"], first["lesson_id"]);

    let (case, _) = successful_json(
        get_in(
            &data_dir,
            &project_dir,
            PROJECT_A,
            first["problem_id"].as_str().unwrap(),
        ),
        "get replayed case",
    );
    assert_eq!(case["problem"]["provenance"]["uri"], "agentdash:EXP-17");
    assert_eq!(
        case["current_lessons"][0]["provenance"]["uri"],
        "agentdash:EXP-17"
    );
    assert_eq!(
        case["events"].as_array().unwrap().len(),
        5,
        "replay must add no events"
    );

    // Another shared ID is another case. A bad ID is rejected.
    let other = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--shared-id", "EXP-18"],
    );
    assert_eq!(other["replay"], false);
    assert_ne!(other["problem_id"], first["problem_id"]);
    let mut command = note_command(&data_dir, &project_dir, PROJECT_A, "off");
    command
        .arg("note")
        .arg(&file)
        .args(["--shared-id", "has space"]);
    failed_output(command, "reject malformed shared ID");
}

#[test]
fn note_with_a_receipt_attaches_an_executed_lesson_and_without_one_downgrades() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    write_project_scope(&project_dir);
    let checker = temp.path().join("checker");
    write_executable(&checker, "#!/bin/sh\nexit 0\n");
    let evidence = project_dir.join("evidence.txt");
    std::fs::write(&evidence, "stable\n").unwrap();

    let (_worker, _) = start_worker(&data_dir, &project_dir);
    let problem = record_problem(
        &data_dir,
        &project_dir,
        THREAD_ORIGIN,
        "cargo registry is read-only",
        &["cargo", "registry", "read-only"],
    );
    let problem_id = artifact_id(&problem).to_string();
    let attempt = record_attempt(
        &data_dir,
        &project_dir,
        THREAD_ORIGIN,
        &problem_id,
        None,
        "set CARGO_HOME to a writable directory",
    );
    let (check, _) = run_check(
        &data_dir,
        &project_dir,
        THREAD_ORIGIN,
        artifact_id(&attempt),
        &[&evidence],
        5,
        &checker,
        &[],
    );
    assert_eq!(check["status"], "passed");
    let receipt_id = artifact_id(&check).to_string();

    let executed = json!({
        "problem": "cargo registry is read-only",
        "symptoms": ["cargo", "registry", "read-only"],
        "fix": "set CARGO_HOME to a writable directory",
        "check": {"method": "executed", "result": "cargo check passed", "receipt_id": receipt_id},
        "applies_when": {"tool": "cargo"},
        "visibility": "project"
    });
    let file = write_case(temp.path(), "executed.json", &executed);
    let mut command = experience_command(&data_dir, &project_dir, THREAD_ORIGIN, "required");
    command.arg("note").arg(&file);
    let (note, _) = successful_json(command, "note with receipt");
    assert_eq!(note["evidence"], "executed");
    assert_eq!(
        note["problem_id"], problem_id,
        "the receipt's case gets the lesson"
    );
    assert_eq!(note["check_id"], receipt_id);

    let mut command = experience_command(&data_dir, &project_dir, THREAD_ORIGIN, "required");
    command.args(["find", "cargo registry read-only", "--tool", "cargo"]);
    let (found, _) = successful_json(command, "find executed lesson");
    assert_eq!(found["lessons"][0]["evidence"], "executed");

    // The same file again finds the lesson already in place.
    let mut command = experience_command(&data_dir, &project_dir, THREAD_ORIGIN, "required");
    command.arg("note").arg(&file);
    let (replayed, _) = successful_json(command, "replay note with receipt");
    assert_eq!(replayed["replay"], true);
    assert_eq!(replayed["lesson_id"], note["lesson_id"]);

    // Only the same submission is a replay. Other guidance, another shared ID,
    // or another receipt each add a lesson instead of returning the old one.
    let mut other_guidance = executed.clone();
    other_guidance["fix"] = json!("set CARGO_HOME and CARGO_TARGET_DIR to writable directories");
    let file = write_case(temp.path(), "other-guidance.json", &other_guidance);
    let mut command = experience_command(&data_dir, &project_dir, THREAD_ORIGIN, "required");
    command.arg("note").arg(&file);
    let (other, _) = successful_json(command, "note with other guidance");
    assert_eq!(other["replay"], false);
    assert_eq!(other["problem_id"], problem_id);
    assert_ne!(other["lesson_id"], note["lesson_id"]);

    let file = write_case(temp.path(), "executed.json", &executed);
    for (expected_replay, label) in [(false, "first use of EXP-9"), (true, "second use of EXP-9")] {
        let mut command = experience_command(&data_dir, &project_dir, THREAD_ORIGIN, "required");
        command
            .arg("note")
            .arg(&file)
            .args(["--shared-id", "EXP-9"]);
        let (by_id, _) = successful_json(command, label);
        assert_eq!(by_id["replay"], expected_replay, "{label}");
        assert_ne!(by_id["lesson_id"], note["lesson_id"], "{label}");
    }

    let second_attempt = record_attempt(
        &data_dir,
        &project_dir,
        THREAD_ORIGIN,
        &problem_id,
        Some(artifact_id(&attempt)),
        "set CARGO_HOME for every build",
    );
    let (second_check, _) = run_check(
        &data_dir,
        &project_dir,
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
    let file = write_case(temp.path(), "other-receipt.json", &other_receipt);
    let mut command = experience_command(&data_dir, &project_dir, THREAD_ORIGIN, "required");
    command.arg("note").arg(&file);
    let (other, _) = successful_json(command, "note with another receipt");
    assert_eq!(other["replay"], false);
    assert_eq!(other["check_id"], artifact_id(&second_check));

    // An unknown or non-check receipt is an error, not a downgrade.
    for bad in ["missing-receipt", problem_id.as_str()] {
        let mut broken = executed.clone();
        broken["check"]["receipt_id"] = json!(bad);
        let file = write_case(temp.path(), "broken.json", &broken);
        let mut command = experience_command(&data_dir, &project_dir, THREAD_ORIGIN, "required");
        command.arg("note").arg(&file);
        failed_output(command, "reject unusable receipt");
    }

    // `executed` with no receipt is the agent's word only, so it reads as observed.
    let mut unverified = executed.clone();
    unverified["check"]
        .as_object_mut()
        .unwrap()
        .remove("receipt_id");
    unverified["problem"] = json!("cargo index lock is stale");
    unverified["symptoms"] = json!(["cargo", "index", "lock"]);
    let file = write_case(temp.path(), "unverified.json", &unverified);
    let mut command = experience_command(&data_dir, &project_dir, THREAD_ORIGIN, "required");
    command.arg("note").arg(&file);
    let (note, _) = successful_json(command, "note executed without receipt");
    assert_eq!(note["evidence"], "observed");
}

#[test]
fn find_includes_shared_lessons_by_default_and_get_follows_them() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let shared_file = write_case(temp.path(), "shared.json", &example_case());
    let mut private_case = example_case();
    private_case["problem"] = json!("conda solver stalls on the login node");
    private_case["symptoms"] = json!(["conda", "solver", "stalls"]);
    private_case["applies_when"] = json!({"tool": "uv"});
    private_case["visibility"] = json!("project");
    let private_file = write_case(temp.path(), "private.json", &private_case);

    let shared = note_case(&data_dir, &project_dir, PROJECT_A, &shared_file, &[]);
    let private = note_case(&data_dir, &project_dir, PROJECT_A, &private_file, &[]);

    // Another project sees the shared lesson by default, and nothing with --project-only.
    let found = find_in(
        &data_dir,
        &project_dir,
        PROJECT_B,
        "uv cache read-only",
        &[],
    );
    assert_eq!(found["status"], "matches", "{found}");
    assert_eq!(
        found["lessons"][0]["artifact"]["artifact_id"],
        shared["lesson_id"]
    );
    let restricted = find_in(
        &data_dir,
        &project_dir,
        PROJECT_B,
        "uv cache read-only",
        &["--project-only"],
    );
    assert_eq!(restricted["status"], "abstain");
    assert_eq!(restricted["reason"]["reason"], "no_match");
    // The owner project still finds its own lesson with --project-only.
    let own = find_in(
        &data_dir,
        &project_dir,
        PROJECT_A,
        "uv cache read-only",
        &["--project-only"],
    );
    assert_eq!(own["status"], "matches");

    // A project-visibility lesson never leaves its project.
    let hidden = find_in(
        &data_dir,
        &project_dir,
        PROJECT_B,
        "conda solver stalls",
        &[],
    );
    assert_eq!(hidden["status"], "abstain", "{hidden}");

    // `get` follows a shared lesson across projects and refuses a private one.
    let (case, _) = successful_json(
        get_in(
            &data_dir,
            &project_dir,
            PROJECT_B,
            shared["problem_id"].as_str().unwrap(),
        ),
        "get shared case from another project",
    );
    assert_eq!(case["problem"]["project_id"], PROJECT_A);
    let refused = failed_output(
        get_in(
            &data_dir,
            &project_dir,
            PROJECT_B,
            private["problem_id"].as_str().unwrap(),
        ),
        "get private case from another project",
    );
    assert!(String::from_utf8_lossy(&refused.stderr).contains("another project"));
    successful_json(
        get_in(
            &data_dir,
            &project_dir,
            PROJECT_A,
            private["problem_id"].as_str().unwrap(),
        ),
        "get private case in its own project",
    );
}

#[test]
fn note_rejects_an_explicit_null_for_every_optional_field() {
    let temp = tempfile::tempdir().unwrap();
    let work_dir = temp.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let data_dir = temp.path().join("data");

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
        let file = write_case(temp.path(), "null.json", &case);
        // `--emit` and a real recording must agree, and a rejected file
        // leaves no store behind.
        for emit in [true, false] {
            let mut command = note_command(&data_dir, &work_dir, PROJECT_A, "off");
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
    assert!(!data_dir.exists());
}

#[test]
fn note_replays_only_the_same_submission() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());

    // Without a shared ID, the same canonical content is the same submission.
    let first = note_case(&data_dir, &project_dir, PROJECT_A, &file, &[]);
    assert_eq!(first["replay"], false);
    let again = note_case(&data_dir, &project_dir, PROJECT_A, &file, &[]);
    assert_eq!(again["replay"], true);
    assert_eq!(again["problem_id"], first["problem_id"]);
    assert_eq!(again["lesson_id"], first["lesson_id"]);

    // `failed`, `evidence`, and `visibility` are not part of that content.
    let mut loose = example_case();
    loose["failed"] = json!(["a different dead end"]);
    loose["evidence"] = json!([]);
    loose["visibility"] = json!("project");
    let loose_file = write_case(temp.path(), "loose.json", &loose);
    let replay = note_case(&data_dir, &project_dir, PROJECT_A, &loose_file, &[]);
    assert_eq!(replay["replay"], true);
    assert_eq!(replay["lesson_id"], first["lesson_id"]);

    // Any change to problem, symptoms, fix, check, or applies_when is a new case.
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
            c["applies_when"]["os"] = json!("linux");
        }),
    ];
    for (label, edit) in edits {
        let mut changed = example_case();
        edit(&mut changed);
        let changed_file = write_case(temp.path(), "changed.json", &changed);
        let outcome = note_case(&data_dir, &project_dir, PROJECT_A, &changed_file, &[]);
        assert_eq!(outcome["replay"], false, "{label} must make a new case");
        assert_ne!(outcome["problem_id"], first["problem_id"], "{label}");
    }

    // With a shared ID, only the same ID is a replay, even for identical content.
    let by_id = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--shared-id", "EXP-30"],
    );
    assert_eq!(by_id["replay"], false);
    assert_ne!(by_id["problem_id"], first["problem_id"]);
    let by_id_again = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--shared-id", "EXP-30"],
    );
    assert_eq!(by_id_again["replay"], true);
    assert_eq!(by_id_again["problem_id"], by_id["problem_id"]);
    let other_id = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--shared-id", "EXP-31"],
    );
    assert_eq!(other_id["replay"], false);
    assert_ne!(other_id["problem_id"], by_id["problem_id"]);

    // Another project never replays this project's case.
    let elsewhere = note_case(&data_dir, &project_dir, PROJECT_B, &file, &[]);
    assert_eq!(elsewhere["replay"], false);
}

#[test]
fn get_from_another_project_hides_project_only_lessons() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "shared.json", &example_case());
    let noted = note_case(&data_dir, &project_dir, PROJECT_A, &file, &[]);
    let problem_id = noted["problem_id"].as_str().unwrap();

    // A second lesson on the same case that stays in project A.
    let secret = "PRIVATE-GUIDANCE-FOR-PROJECT-A-ONLY";
    let mut record = note_command(&data_dir, &project_dir, PROJECT_A, "off");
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

    let (own, own_text) = successful_json(
        get_in(&data_dir, &project_dir, PROJECT_A, problem_id),
        "get in the owner project",
    );
    assert!(own_text.contains(secret));
    assert_eq!(own["current_lessons"].as_array().unwrap().len(), 2);

    let (other, other_text) = successful_json(
        get_in(&data_dir, &project_dir, PROJECT_B, problem_id),
        "get from another project",
    );
    assert!(
        !other_text.contains(secret),
        "project-only guidance leaked to another project:\n{other_text}"
    );
    assert!(other_text.contains("set UV_CACHE_DIR to a turn-local directory"));
    let lessons = other["current_lessons"].as_array().unwrap();
    assert_eq!(lessons.len(), 1);
    assert_eq!(lessons[0]["experience"]["visibility"], "shared");
    assert_eq!(other["resolution_state"], "resolved");
    let kinds = other["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["experience"]["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        ["problem", "attempt", "attempt", "observed_check", "lesson"]
    );
}

/// Chunk rows and canonical task artifacts of the whole store.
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

const FULL_KINDS: [&str; 5] = ["problem", "attempt", "attempt", "observed_check", "lesson"];

#[test]
fn a_full_note_writes_one_row_per_artifact() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());

    let note = note_case(&data_dir, &project_dir, PROJECT_A, &file, &[]);

    // Problem, two attempts, check, lesson.
    assert_eq!(store_counts(&data_dir), (5, 5));
    assert_eq!(note["rows_written"], 5);
}

#[test]
fn a_compact_note_stores_the_whole_case_with_one_searchable_row() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());

    let note = note_case(&data_dir, &project_dir, PROJECT_A, &file, &["--compact"]);

    assert_eq!(store_counts(&data_dir), (1, 5));
    assert_eq!(note["rows_written"], 1);
    assert_eq!(note["replay"], false);
    let problem_id = note["problem_id"].as_str().unwrap();
    let (case, _) = successful_json(
        get_in(&data_dir, &project_dir, PROJECT_A, problem_id),
        "get compact case",
    );
    assert_eq!(case["resolution_state"], "resolved");
    assert_eq!(event_kinds(&case), FULL_KINDS);
    assert_eq!(case["current_lessons"][0]["artifact_id"], note["lesson_id"]);
    assert_eq!(
        case["events"][3]["experience"]["attempt_id"],
        case["events"][2]["artifact_id"]
    );
}

#[test]
fn find_returns_the_lesson_of_a_compact_case() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());
    let note = note_case(&data_dir, &project_dir, PROJECT_A, &file, &["--compact"]);

    let found = find_in(
        &data_dir,
        &project_dir,
        PROJECT_A,
        "uv cache read-only",
        &[],
    );

    assert_eq!(found["status"], "matches", "{found}");
    assert_eq!(
        found["lessons"][0]["artifact"]["artifact_id"],
        note["lesson_id"]
    );
    assert_eq!(
        found["lessons"][0]["artifact"]["experience"]["guidance"],
        "set UV_CACHE_DIR to a turn-local directory"
    );
}

#[test]
fn a_compact_note_replays_by_shared_id_and_by_content() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());

    let by_id = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--compact", "--shared-id", "EXP-40"],
    );
    let by_id_again = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--compact", "--shared-id", "EXP-40"],
    );
    assert_eq!(by_id_again["replay"], true);
    assert_eq!(by_id_again["rows_written"], 0);
    assert_eq!(by_id_again["problem_id"], by_id["problem_id"]);
    assert_eq!(by_id_again["lesson_id"], by_id["lesson_id"]);
    assert_eq!(store_counts(&data_dir), (1, 5));

    let (case, _) = successful_json(
        get_in(
            &data_dir,
            &project_dir,
            PROJECT_A,
            by_id["problem_id"].as_str().unwrap(),
        ),
        "get compact case",
    );
    assert_eq!(case["problem"]["provenance"]["uri"], "agentdash:EXP-40");
    assert_eq!(
        case["current_lessons"][0]["provenance"]["uri"],
        "agentdash:EXP-40"
    );

    // Without an ID, the same content is the same submission.
    let by_content = note_case(&data_dir, &project_dir, PROJECT_B, &file, &["--compact"]);
    assert_eq!(by_content["replay"], false);
    let by_content_again = note_case(&data_dir, &project_dir, PROJECT_B, &file, &["--compact"]);
    assert_eq!(by_content_again["replay"], true);
    assert_eq!(by_content_again["lesson_id"], by_content["lesson_id"]);
    assert_eq!(store_counts(&data_dir), (2, 10));
}

#[test]
fn a_case_stored_in_full_is_not_stored_again_by_a_compact_note() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());
    let full = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--shared-id", "EXP-41"],
    );
    assert_eq!(store_counts(&data_dir), (5, 5));

    let again = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--compact", "--shared-id", "EXP-41"],
    );

    assert_eq!(again["replay"], true);
    assert_eq!(again["problem_id"], full["problem_id"]);
    assert_eq!(again["lesson_id"], full["lesson_id"]);
    assert_eq!(store_counts(&data_dir), (5, 5));
}

#[test]
fn a_correction_of_a_compact_lesson_is_searchable_and_supersedes_it() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());
    let note = note_case(&data_dir, &project_dir, PROJECT_A, &file, &["--compact"]);

    let mut command = note_command(&data_dir, &project_dir, PROJECT_A, "off");
    command.args(["record", "--json"]).arg(
        json!({"event": {
            "kind": "correction",
            "problem_id": note["problem_id"],
            "supersedes_id": note["lesson_id"],
            "replacement": {
                "problem_id": note["problem_id"],
                "supporting_check_id": note["check_id"],
                "guidance": "set UV_CACHE_DIR to /tmp/uv-cache",
                "symptom_terms": ["uv", "cache", "read-only"],
                "applicability": {"tool": "uv"},
                "visibility": "shared",
                "evidence": "observed"
            }
        }})
        .to_string(),
    );
    let correction = successful_json(command, "correct a compact lesson").0;

    // The lesson row and the correction row are the only searchable rows.
    assert_eq!(store_counts(&data_dir), (2, 6));
    let found = find_in(
        &data_dir,
        &project_dir,
        PROJECT_A,
        "uv cache read-only",
        &[],
    );
    assert_eq!(found["status"], "matches", "{found}");
    assert_eq!(found["lessons"].as_array().unwrap().len(), 1);
    assert_eq!(
        found["lessons"][0]["artifact"]["artifact_id"],
        correction["artifact_id"]
    );
    let (case, _) = successful_json(
        get_in(
            &data_dir,
            &project_dir,
            PROJECT_A,
            note["problem_id"].as_str().unwrap(),
        ),
        "get corrected compact case",
    );
    assert_eq!(case["current_lessons"].as_array().unwrap().len(), 1);
    assert_eq!(
        case["current_lessons"][0]["artifact_id"],
        correction["artifact_id"]
    );
}

#[test]
fn compact_with_emit_validates_and_stores_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let work_dir = temp.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let data_dir = temp.path().join("never-created");
    let file = write_case(temp.path(), "case.json", &example_case());

    let mut command = base_command(&data_dir, &work_dir);
    command
        .args(["experience", "note"])
        .arg(&file)
        .args(["--compact", "--emit"]);
    let (canonical, _) = successful_json(command, "emit compact case");

    assert_eq!(canonical, example_case());
    assert!(!data_dir.exists(), "--emit must not create the data dir");
}

fn experience_in(data_dir: &Path, project_dir: &Path, project: &str, args: &[&str]) -> Command {
    let mut command = note_command(data_dir, project_dir, project, "off");
    command.args(args);
    command
}

/// A case for a machine that is not the one the test runs on.
fn remote_case() -> Value {
    let mut case = example_case();
    case["applies_when"] = json!({"machine": "some-other-machine"});
    case
}

/// `find` used to pass the calling machine as the `machine` filter, which
/// hid every lesson recorded on another machine.
#[test]
fn find_without_a_machine_returns_a_lesson_recorded_on_another_machine() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &remote_case());
    let note = note_case(&data_dir, &project_dir, PROJECT_A, &file, &[]);

    let find = |extra: &[&str]| {
        let mut command = experience_in(&data_dir, &project_dir, PROJECT_B, &["find", "uv cache"]);
        command.args(extra);
        successful_json(command, "experience find").0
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

    // `--strict` keeps the old filter, and an explicit machine always filters.
    assert_eq!(find(&["--strict"])["reason"]["reason"], "no_match");
    assert_eq!(
        find(&["--machine", "a-third-machine"])["reason"]["reason"],
        "no_match"
    );
    let exact = find(&["--machine", "some-other-machine", "--strict"]);
    assert_eq!(exact["status"], "matches", "{exact}");
    assert!(exact["lessons"][0].get("unverified_conditions").is_none());
}

/// The `bm25-only` variant returns raw rank scores, far below the semantic
/// threshold, so a row that only the keyword index matches is no match.
#[test]
fn bm25_only_scores_never_match_without_a_shared_word() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());
    note_case(&data_dir, &project_dir, PROJECT_A, &file, &[]);

    // The row of the lesson holds its role, which the keyword index finds.
    let (found, _) = successful_json(
        experience_in(
            &data_dir,
            &project_dir,
            PROJECT_A,
            &["find", "experience_lesson"],
        ),
        "experience find",
    );
    assert_eq!(found["status"], "abstain", "{found}");
    assert_eq!(found["reason"]["reason"], "no_match");
}

#[test]
fn outcome_retire_and_reflect_work_through_the_cli() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
    let file = write_case(temp.path(), "case.json", &example_case());
    let note = note_case(
        &data_dir,
        &project_dir,
        PROJECT_A,
        &file,
        &["--shared-id", "EXP-17"],
    );
    let problem_id = note["problem_id"].as_str().unwrap();
    let run = |project: &str, args: &[&str]| {
        successful_json(
            experience_in(&data_dir, &project_dir, project, args),
            "experience command",
        )
        .0
    };

    // Exactly one result flag is required.
    for args in [
        vec!["outcome", problem_id],
        vec!["outcome", problem_id, "--helped", "--failed"],
    ] {
        failed_output(
            experience_in(&data_dir, &project_dir, PROJECT_A, &args),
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

    // The text views name the case, its conditions, evidence and reuse.
    let text = |args: &[&str]| {
        let output = successful_output(
            experience_in(&data_dir, &project_dir, PROJECT_A, args),
            "human output",
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let human = text(&["find", "uv cache read-only", "--human"]);
    assert_eq!(
        human,
        format!(
            "1. set UV_CACHE_DIR to a turn-local directory\n   \
             problem: uv cache is read-only in the Codex sandbox\n   \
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

    // Retiring takes the lesson out of `find` and into the retired count.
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
        experience_in(&data_dir, &project_dir, PROJECT_A, &["retire", problem_id]),
        "retire without a reason",
    );
}

#[test]
fn note_jsonl_stores_a_batch_in_one_run_and_reports_each_bad_line() {
    let temp = tempfile::tempdir().unwrap();
    let project_dir = temp.path().join("project");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&project_dir).unwrap();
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
    let file = temp.path().join("cases.jsonl");
    std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    let ingest = |file: &str| {
        let mut command = experience_in(
            &data_dir,
            &project_dir,
            PROJECT_A,
            &["note", file, "--jsonl", "--compact"],
        );
        command.stdin(Stdio::piped());
        command
    };

    let (report, _) = successful_json(ingest(file.to_str().unwrap()), "note --jsonl");
    assert_eq!(report["processed"], 3, "{report}");
    assert_eq!(report["created"], 2);
    assert_eq!(report["failed"], 1);
    assert_eq!(report["errors"][0]["line"], 3);
    // Compact: one searchable row for each lesson, none for the sync events.
    assert_eq!(store_counts(&data_dir).0, 2);

    // The second case went to its envelope's project with its hub state.
    let (found, _) = successful_json(
        experience_in(
            &data_dir,
            &project_dir,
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

    // Stdin works too, and the same lines again store nothing.
    let mut child = ingest("-").stdout(Stdio::piped()).spawn().unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all((lines.join("\n") + "\n").as_bytes())
            .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["created"], 0, "{report}");
    assert_eq!(report["replayed"], 2);
    assert_eq!(store_counts(&data_dir).0, 2);

    // `--jsonl` takes its shared IDs from the lines.
    let mut command = ingest(file.to_str().unwrap());
    command.args(["--shared-id", "EXP-9"]);
    failed_output(command, "note --jsonl with --shared-id");
}
