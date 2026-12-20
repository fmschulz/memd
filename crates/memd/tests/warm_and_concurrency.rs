//! Consolidated warm worker lifecycle, write routing, socket security,
//! read-your-writes, concurrent writer storms, legacy orphan HNSW sweep,
//! cross-process writer lock, and read-only store integration tests.

use std::path::Path;
use std::time::Duration;

use memd::store::persistent::{PersistentStore, PersistentStoreConfig};
use memd::MemdError;

fn light_store_config(data_dir: &Path, read_only: bool) -> PersistentStoreConfig {
    PersistentStoreConfig {
        data_dir: data_dir.to_path_buf(),
        read_only,
        enable_dense_search: false,
        enable_hybrid_search: false,
        backfill_hnsw_on_startup: false,
        ..Default::default()
    }
}

/// Top-level helper invoked by `writer_lock_cross_process::writer_lock_blocks_second_process`
/// via `current_exe() --exact lock_holder_helper`.
#[test]
fn lock_holder_helper() {
    let Some(data_dir) = std::env::var_os("MEMD_LOCK_HOLDER_DIR") else {
        return;
    };
    let data_dir = std::path::PathBuf::from(data_dir);
    let _store = PersistentStore::open(light_store_config(&data_dir, false))
        .expect("holder opens writer store");
    std::fs::write(data_dir.join("holder_ready"), b"ready\n").expect("write ready marker");
    std::thread::sleep(Duration::from_secs(8));
}

/// Top-level helper invoked by `writer_lock_cross_process::writer_lock_blocks_second_process`
/// via `current_exe() --exact lock_contender_helper` with `MEMD_WRITER_LOCK_TIMEOUT_MS=500`
/// isolated to its own process environment so sibling tests are never affected.
#[test]
fn lock_contender_helper() {
    let Some(data_dir) = std::env::var_os("MEMD_LOCK_CONTENDER_DIR") else {
        return;
    };
    let expected_pid = std::env::var("MEMD_LOCK_EXPECTED_PID").expect("expected holder pid");
    let data_dir = std::path::PathBuf::from(data_dir);
    let err = match PersistentStore::open(light_store_config(&data_dir, false)) {
        Ok(store) => {
            drop(store);
            panic!("second writer unexpectedly acquired lock");
        }
        Err(err) => err,
    };
    match &err {
        MemdError::WriterLockHeld { holder, .. } => {
            assert!(
                holder.contains(&format!("pid={expected_pid}")),
                "holder line should name child pid {expected_pid}; holder={holder:?}"
            );
        }
        other => panic!("expected WriterLockHeld, got {other:?}"),
    }
    assert!(
        err.to_string().contains(&format!("pid={expected_pid}")),
        "display should include holder pid: {err}"
    );
}

mod writer_lock_cross_process {
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn writer_lock_blocks_second_process() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("store");
        std::fs::create_dir_all(&data_dir).unwrap();

        let mut holder = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lock_holder_helper", "--nocapture"])
            .env("MEMD_LOCK_HOLDER_DIR", &data_dir)
            .spawn()
            .expect("spawn lock holder helper");

        let marker = data_dir.join("holder_ready");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !marker.exists() {
            if Instant::now() >= deadline {
                let status = holder.try_wait().expect("poll holder");
                panic!("lock holder did not become ready within 30s; child status: {status:?}");
            }
            if let Some(status) = holder.try_wait().expect("poll holder") {
                panic!("lock holder exited before ready: {status}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let contender = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lock_contender_helper", "--nocapture"])
            .env("MEMD_LOCK_CONTENDER_DIR", &data_dir)
            .env("MEMD_LOCK_EXPECTED_PID", holder.id().to_string())
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "500")
            .output()
            .expect("run lock contender helper");
        assert!(
            contender.status.success(),
            "contender failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&contender.stdout),
            String::from_utf8_lossy(&contender.stderr)
        );

        let status = holder.wait().expect("wait holder");
        assert!(status.success(), "lock holder failed: {status}");
    }
}

#[cfg(unix)]
mod warm_helpers {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use serde_json::Value;

    /// MiniLM keeps eight concurrent debug-build embeds under the 30 s warm
    /// client timeout; the default model, bge-small, costs about twice as much.
    pub const MINILM_ARGS: [&str; 2] = ["--embedding-model", "all-minilm"];

    pub fn memd_cmd() -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_memd"));
        // Isolate the worker cap from concurrent memd test activity.
        command.env("MEMD_WARM_MAX_WORKERS", "1000000");
        command
    }

    #[derive(Debug)]
    pub struct WorkerGuard {
        pub data_dir: PathBuf,
    }

    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            let _ = memd_cmd()
                .arg("--data-dir")
                .arg(&self.data_dir)
                .args(["warm", "stop"])
                .output();

            for pid in warm_pids(&self.data_dir) {
                if pid_is_running(pid) {
                    sigkill(pid);
                }
            }

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let pids = warm_worker_cmdline_pids(&self.data_dir);
                if pids.is_empty() {
                    break;
                }
                for pid in pids {
                    sigkill(pid);
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    pub fn nonce() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos()
    }

    pub fn warm_pid_files(data_dir: &Path) -> Vec<PathBuf> {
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

    pub fn warm_socket_files(data_dir: &Path) -> Vec<PathBuf> {
        let warm_dir = data_dir.join("warm");
        let Ok(entries) = std::fs::read_dir(warm_dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path().join("memd.sock"))
            .filter(|path| path.exists())
            .collect()
    }

    pub fn read_pid_file(path: &Path) -> Option<u32> {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.lines().next()?.trim().parse::<u32>().ok())
    }

    pub fn warm_pids(data_dir: &Path) -> Vec<u32> {
        warm_pid_files(data_dir)
            .into_iter()
            .filter_map(|path| read_pid_file(&path))
            .collect()
    }

    pub fn pid_is_running(pid: u32) -> bool {
        Path::new("/proc").join(pid.to_string()).exists()
    }

    pub fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !pid_is_running(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        !pid_is_running(pid)
    }

    pub fn sigkill(pid: u32) {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return;
        };
        let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    fn warm_worker_cmdline_pids(data_dir: &Path) -> Vec<u32> {
        let data_dir = data_dir.to_string_lossy();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let pid = entry.file_name().to_string_lossy().parse::<u32>().ok()?;
                let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
                let cmdline = String::from_utf8_lossy(&cmdline);
                if cmdline.contains("warm-worker") && cmdline.contains(data_dir.as_ref()) {
                    Some(pid)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn parse_worker_pid(stdout: &[u8], data_dir: &Path) -> u32 {
        let value: Value = serde_json::from_slice(stdout).expect("warm command JSON");
        value
            .get("pid")
            .and_then(Value::as_u64)
            .or_else(|| value.pointer("/result/pid").and_then(Value::as_u64))
            .and_then(|pid| u32::try_from(pid).ok())
            .or_else(|| warm_pids(data_dir).into_iter().next())
            .expect("worker pid")
    }

    pub fn start_worker(data_dir: &Path, extra_args: &[&str]) -> (WorkerGuard, u32) {
        let output = memd_cmd()
            .arg("--data-dir")
            .arg(data_dir)
            .args(extra_args)
            .args(["warm", "start"])
            .output()
            .expect("run memd warm start");
        assert!(
            output.status.success(),
            "warm start failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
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

    pub fn stop_worker(data_dir: &Path) {
        let output = memd_cmd()
            .arg("--data-dir")
            .arg(data_dir)
            .args(["warm", "stop"])
            .output()
            .expect("run memd warm stop");
        assert!(
            output.status.success(),
            "warm stop failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
    }

    pub fn unreadable_active_chunks(stdout: &str) -> Option<u64> {
        if let Ok(json) = serde_json::from_str::<Value>(stdout) {
            if let Some(count) = json
                .get("totals")
                .and_then(|totals| totals.get("unreadable_active_chunks"))
                .and_then(Value::as_u64)
            {
                return Some(count);
            }
        }
        ["unreadable_active_chunks:", "unreadable_active:"]
            .iter()
            .find_map(|needle| {
                let start = stdout.find(needle)? + needle.len();
                let digits: String = stdout[start..]
                    .chars()
                    .skip_while(|ch| !ch.is_ascii_digit())
                    .take_while(|ch| ch.is_ascii_digit())
                    .collect();
                if digits.is_empty() {
                    None
                } else {
                    digits.parse().ok()
                }
            })
    }
}

#[cfg(unix)]
mod warm_worker_lifecycle {
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    use tempfile::tempdir;

    use super::warm_helpers::*;

    const WRITERS: usize = 8;

    fn warm_status_pid(data_dir: &Path) -> u32 {
        let output = memd_cmd()
            .arg("--data-dir")
            .arg(data_dir)
            .args(["warm", "status"])
            .output()
            .expect("run memd warm status");
        assert!(
            output.status.success(),
            "warm status failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        parse_worker_pid(&output.stdout, data_dir)
    }

    fn add_command(
        data_dir: &Path,
        warm: &str,
        tenant: &str,
        project: &str,
        text: &str,
    ) -> Command {
        let mut command = memd_cmd();
        command
            .arg("--data-dir")
            .arg(data_dir)
            .args(MINILM_ARGS)
            .args([
                "add",
                "--warm",
                warm,
                "--tenant-id",
                tenant,
                "--project-id",
                project,
                "--chunk-type",
                "summary",
                "--tags",
                "kind:note",
                "--text",
            ])
            .arg(text);
        command
    }

    fn spawn_lifecycle_round(
        data_dir: &Path,
        round: usize,
        nonce_val: u128,
    ) -> Vec<(usize, String, Child)> {
        (0..WRITERS)
            .map(|writer| {
                let token = format!("lifecycle_w{writer}_r{round}_{nonce_val}");
                let child = add_command(
                    data_dir,
                    "auto",
                    "storm",
                    "storm",
                    &format!("lifecycle writer {writer} round {round} token {token}"),
                )
                .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "15000")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn memd add");
                (writer, token, child)
            })
            .collect()
    }

    fn wait_lifecycle_round(
        children: Vec<(usize, String, Child)>,
        acknowledged: &mut Vec<String>,
        require_all: bool,
    ) -> Vec<String> {
        let mut diagnostics = Vec::new();
        for (writer, token, child) in children {
            let output = child.wait_with_output().expect("wait for memd add");
            if output.status.success() {
                acknowledged.push(token);
            } else {
                let diagnostic = format!(
                    "writer={writer} status={} stderr={}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                eprintln!("non-zero add exit: {diagnostic}");
                diagnostics.push(diagnostic);
            }
        }
        if require_all {
            assert!(
                diagnostics.is_empty(),
                "all lifecycle adds should succeed; diagnostics:\n{}",
                diagnostics.join("\n")
            );
        }
        diagnostics
    }

    fn assert_export_contains(data_dir: &Path, tenant: &str, tokens: &[String]) {
        let output = memd_cmd()
            .arg("--data-dir")
            .arg(data_dir)
            .args(["export", "--tenant-id", tenant, "--format", "json"])
            .output()
            .expect("run memd export");
        assert!(
            output.status.success(),
            "export failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let missing: Vec<_> = tokens
            .iter()
            .filter(|token| !stdout.contains(token.as_str()))
            .cloned()
            .collect();
        assert!(
            missing.is_empty(),
            "export missed acknowledged tokens:\n{}\nstdout:\n{}",
            missing.join("\n"),
            stdout
        );
    }

    #[test]
    fn kill9_mid_storm_recovers_with_fresh_worker_and_no_data_loss() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, pid0) = start_worker(&data_dir, &MINILM_ARGS);
        let nonce_val = nonce();
        let mut acknowledged = Vec::new();

        let round0 = spawn_lifecycle_round(&data_dir, 0, nonce_val);
        wait_lifecycle_round(round0, &mut acknowledged, true);

        let round1 = spawn_lifecycle_round(&data_dir, 1, nonce_val);
        std::thread::sleep(Duration::from_millis(150));
        sigkill(pid0);
        let diagnostics = wait_lifecycle_round(round1, &mut acknowledged, false);
        if !diagnostics.is_empty() {
            eprintln!(
                "round 1 tolerated non-zero exits after SIGKILL:\n{}",
                diagnostics.join("\n")
            );
        }
        assert!(
            wait_for_pid_exit(pid0, Duration::from_secs(10)),
            "worker pid {pid0} still running after SIGKILL"
        );

        let round2 = spawn_lifecycle_round(&data_dir, 2, nonce_val);
        wait_lifecycle_round(round2, &mut acknowledged, true);

        let final_token = format!("lifecycle_final_{nonce_val}");
        let final_add = add_command(
            &data_dir,
            "required",
            "storm",
            "storm",
            &format!("lifecycle final token {final_token}"),
        )
        .output()
        .expect("run final required add");
        assert!(
            final_add.status.success(),
            "final required add failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&final_add.stderr),
            String::from_utf8_lossy(&final_add.stdout)
        );
        acknowledged.push(final_token.clone());

        let pid1 = warm_status_pid(&data_dir);
        assert_ne!(pid1, pid0, "fresh worker reused killed pid {pid0}");
        assert!(
            pid_is_running(pid1),
            "fresh worker pid {pid1} is not running"
        );

        let search = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .args([
                "search",
                "--warm",
                "required",
                "--tenant-id",
                "storm",
                "--query",
            ])
            .arg(&final_token)
            .output()
            .expect("run required search");
        assert!(
            search.status.success(),
            "search failed: stderr:\n{}",
            String::from_utf8_lossy(&search.stderr)
        );
        let search_stdout = String::from_utf8_lossy(&search.stdout);
        assert!(
            search_stdout.contains(&final_token),
            "search did not contain {final_token}:\n{search_stdout}"
        );

        stop_worker(&data_dir);
        assert_export_contains(&data_dir, "storm", &acknowledged);

        let audit = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .args(["audit", "--tenant-id", "storm", "--format", "json"])
            .output()
            .expect("run memd audit");
        assert!(
            audit.status.success(),
            "audit failed: stderr:\n{}",
            String::from_utf8_lossy(&audit.stderr)
        );
        let audit_stdout = String::from_utf8_lossy(&audit.stdout);
        let unreadable = unreadable_active_chunks(&audit_stdout).unwrap_or_else(|| {
            panic!("audit output did not report unreadable chunks:\n{audit_stdout}")
        });
        assert_eq!(unreadable, 0, "audit stdout:\n{audit_stdout}");

        drop(guard);
    }

    #[test]
    fn maintenance_against_live_worker_fails_actionably_then_succeeds_after_stop() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, pid) = start_worker(&data_dir, &MINILM_ARGS);

        let maintenance = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "300")
            .args(["maintenance"])
            .output()
            .expect("run memd maintenance");
        assert!(
            !maintenance.status.success(),
            "maintenance unexpectedly succeeded while worker {pid} was live"
        );
        let stderr = String::from_utf8_lossy(&maintenance.stderr);
        assert!(
            stderr.contains("writer lock held by another process"),
            "stderr:\n{stderr}"
        );
        assert!(stderr.contains("memd warm stop"), "stderr:\n{stderr}");

        stop_worker(&data_dir);

        let maintenance = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "300")
            .args(["maintenance"])
            .output()
            .expect("run memd maintenance after stop");
        assert!(
            maintenance.status.success(),
            "maintenance after stop failed: stderr:\n{}",
            String::from_utf8_lossy(&maintenance.stderr)
        );

        drop(guard);
    }

    #[test]
    fn stale_socket_and_pid_file_do_not_block_single_client_respawn() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, pid0) = start_worker(&data_dir, &MINILM_ARGS);

        sigkill(pid0);
        assert!(
            wait_for_pid_exit(pid0, Duration::from_secs(10)),
            "worker pid {pid0} still running after SIGKILL"
        );
        assert!(!warm_socket_files(&data_dir).is_empty());
        assert!(!warm_pid_files(&data_dir).is_empty());

        let token = format!("stale_respawn_{}", nonce());
        let add = add_command(
            &data_dir,
            "required",
            "storm",
            "storm",
            &format!("stale respawn token {token}"),
        )
        .output()
        .expect("run required add after SIGKILL");
        assert!(
            add.status.success(),
            "required add after SIGKILL failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&add.stderr),
            String::from_utf8_lossy(&add.stdout)
        );

        let pid1 = warm_pid_files(&data_dir)
            .into_iter()
            .find_map(|path| read_pid_file(&path))
            .expect("worker-written pid file");
        assert_ne!(pid1, pid0, "pid file still points at killed worker {pid0}");
        assert!(pid_is_running(pid1));

        stop_worker(&data_dir);
        drop(guard);
    }

    #[test]
    fn idle_timeout_exits_worker_and_releases_writer_lock() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let output = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .args(["warm", "start"])
            .env("MEMD_WARM_IDLE_TIMEOUT_SECS", "1")
            .output()
            .expect("run memd warm start");
        assert!(
            output.status.success(),
            "warm start failed: stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let guard = WorkerGuard {
            data_dir: data_dir.clone(),
        };
        let pid = parse_worker_pid(&output.stdout, &data_dir);

        assert!(
            wait_for_pid_exit(pid, Duration::from_secs(15)),
            "worker pid {pid} did not exit after the idle timeout"
        );

        let maintenance = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("maintenance")
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "2000")
            .output()
            .expect("run memd maintenance");
        assert!(
            maintenance.status.success(),
            "maintenance could not take the writer lock after idle exit: stderr:\n{}",
            String::from_utf8_lossy(&maintenance.stderr)
        );

        drop(guard);
    }
}

#[cfg(unix)]
mod warm_write_routing {
    use std::fs::Permissions;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use serde_json::Value;
    use tempfile::tempdir;

    use super::warm_helpers::*;

    fn start_worker_from(data_dir: &Path, project_dir: &Path) -> (WorkerGuard, u32) {
        let output = memd_cmd()
            .current_dir(project_dir)
            .arg("--data-dir")
            .arg(data_dir)
            .args(["--search-variant", "bm25-only", "warm", "start"])
            .output()
            .expect("run memd warm start from project");
        assert!(
            output.status.success(),
            "warm start failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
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

    fn write_project_scope(project_dir: &Path, tenant_id: &str, project_id: &str) {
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

    fn add_command(data_dir: &Path, warm: &str, token: &str) -> Command {
        let mut command = memd_cmd();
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
                "kind:note",
                "--text",
            ])
            .arg(format!("warm write routing token {token}"));
        command
    }

    fn export_contains(data_dir: &Path, token: &str) {
        let output = memd_cmd()
            .arg("--data-dir")
            .arg(data_dir)
            .args(["export", "--tenant-id", "t", "--format", "json"])
            .output()
            .expect("run memd export");
        assert!(
            output.status.success(),
            "export failed: stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(token),
            "export did not contain {token}:\n{stdout}"
        );
    }

    #[test]
    fn add_via_worker_is_durable_and_lock_proof() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, pid) = start_worker(&data_dir, &[]);
        let token = format!("worker_durable_{}", nonce());

        let output = add_command(&data_dir, "required", &token)
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "1")
            .output()
            .expect("run memd add through worker");
        assert!(
            output.status.success(),
            "worker add failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );

        assert!(pid_is_running(pid), "worker pid {pid} stopped after add");
        assert_eq!(warm_pids(&data_dir).into_iter().next(), Some(pid));

        stop_worker(&data_dir);
        assert!(wait_for_pid_exit(pid, Duration::from_secs(10)));
        export_contains(&data_dir, &token);
        drop(guard);
    }

    #[test]
    fn worker_unreachable_auto_falls_back_to_direct_write() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let warm_dir = data_dir.join("warm");
        std::fs::create_dir_all(&warm_dir).unwrap();
        std::fs::set_permissions(&warm_dir, Permissions::from_mode(0o555)).unwrap();

        let token = format!("auto_fallback_{}", nonce());
        let output = add_command(&data_dir, "auto", &token)
            .output()
            .expect("run memd add with auto warm fallback");
        std::fs::set_permissions(&warm_dir, Permissions::from_mode(0o755)).unwrap();

        assert!(
            output.status.success(),
            "auto fallback add failed: stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(warm_pid_files(&data_dir).is_empty());
        assert_eq!(std::fs::read_dir(&warm_dir).unwrap().count(), 0);
        export_contains(&data_dir, &token);
    }

    #[test]
    fn direct_write_against_live_worker_fails_actionably_and_reads_coexist() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (_guard, pid) = start_worker(&data_dir, &[]);
        let seed = format!("search_seed_{}", nonce());
        let seed_output = add_command(&data_dir, "required", &seed)
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "1")
            .output()
            .expect("seed via worker");
        assert!(seed_output.status.success());

        let direct_token = format!("direct_fail_{}", nonce());
        let direct = add_command(&data_dir, "off", &direct_token)
            .env("MEMD_WRITER_LOCK_TIMEOUT_MS", "500")
            .output()
            .expect("run direct add");
        assert!(!direct.status.success());
        let stderr = String::from_utf8_lossy(&direct.stderr);
        assert!(stderr.contains("writer lock held by another process"));
        assert!(stderr.contains(&format!("pid={pid}")), "stderr:\n{stderr}");
        assert!(stderr.contains("--warm"), "stderr:\n{stderr}");

        let search = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .args([
                "search",
                "--warm",
                "off",
                "--tenant-id",
                "t",
                "--query",
                "seed",
            ])
            .output()
            .expect("run read-only search");
        assert!(
            search.status.success(),
            "search failed while worker was alive: stderr:\n{}",
            String::from_utf8_lossy(&search.stderr)
        );
    }

    #[test]
    fn warm_structured_operations_keep_client_scope_across_working_directories() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let worker_project = tmp.path().join("worker_project");
        let call_project = tmp.path().join("call_project");
        let unscoped_project = tmp.path().join("unscoped_project");
        let malformed_project = tmp.path().join("malformed_project");
        write_project_scope(&worker_project, "worker_tenant", "worker_project");
        write_project_scope(&call_project, "call_tenant", "call_project");
        std::fs::create_dir_all(&unscoped_project).unwrap();
        std::fs::create_dir_all(malformed_project.join(".memd")).unwrap();
        std::fs::write(
            malformed_project.join(".memd/project_scope.json"),
            "{ malformed scope",
        )
        .unwrap();
        let (guard, pid) = start_worker_from(&data_dir, &worker_project);

        let call_output = memd_cmd()
            .current_dir(&call_project)
            .arg("--data-dir")
            .arg(&data_dir)
            .args([
                "--search-variant",
                "bm25-only",
                "call",
                "memory.add",
                "--json",
                r#"{"text":"client scoped warm call","type":"doc"}"#,
                "--warm",
                "required",
            ])
            .output()
            .expect("run scoped call through warm worker");
        assert!(
            call_output.status.success(),
            "warm call failed: stderr:\n{}",
            String::from_utf8_lossy(&call_output.stderr)
        );
        let call_payload: Value = serde_json::from_slice(&call_output.stdout).unwrap();
        let call_chunk_id = call_payload["chunk_id"].as_str().expect("call chunk id");

        let jsonl = r#"{"tool":"memory.add","arguments":{"text":"unscoped warm batch","type":"doc"}}
"#;
        let mut child = memd_cmd()
            .current_dir(&unscoped_project)
            .arg("--data-dir")
            .arg(&data_dir)
            .args([
                "--search-variant",
                "bm25-only",
                "batch",
                "--jsonl",
                "-",
                "--warm",
                "required",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn unscoped batch through warm worker");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(jsonl.as_bytes())
            .unwrap();
        let batch_output = child.wait_with_output().unwrap();
        assert!(
            batch_output.status.success(),
            "warm batch failed: stderr:\n{}",
            String::from_utf8_lossy(&batch_output.stderr)
        );
        let batch_row: Value = serde_json::from_slice(&batch_output.stdout).unwrap();
        assert_eq!(batch_row["ok"], true);
        let batch_chunk_id = batch_row["result"]["chunk_id"]
            .as_str()
            .expect("batch chunk id");

        let continue_jsonl = concat!(
            "{\"tool\":\"memory.add\",\"arguments\":{\"tenant_id\":\"receipt_tenant\",\"text\":\"warm receipt survives\",\"type\":\"doc\"}}\n",
            "{\"tool\":\"memory.add\",\"arguments\":{\"text\":\"must not route\",\"type\":\"doc\"}}\n",
            "{\"tool\":\"memory.search\",\"arguments\":{\"tenant_id\":\"receipt_tenant\",\"query\":\"warm receipt survives\",\"k\":1}}\n"
        );
        let mut continue_child = memd_cmd()
            .current_dir(&malformed_project)
            .arg("--data-dir")
            .arg(&data_dir)
            .args([
                "--search-variant",
                "bm25-only",
                "batch",
                "--jsonl",
                "-",
                "--continue-on-error",
                "--warm",
                "required",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn malformed-scope warm batch");
        continue_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(continue_jsonl.as_bytes())
            .unwrap();
        let continue_output = continue_child.wait_with_output().unwrap();
        assert!(
            continue_output.status.success(),
            "continue-on-error warm batch failed: stderr:\n{}",
            String::from_utf8_lossy(&continue_output.stderr)
        );
        let continue_rows: Vec<Value> = String::from_utf8(continue_output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect();
        assert_eq!(continue_rows.len(), 3);
        assert_eq!(continue_rows[0]["ok"], true);
        assert_eq!(continue_rows[1]["ok"], false);
        assert!(continue_rows[1]["error"]
            .as_str()
            .unwrap()
            .contains("malformed"));
        assert_eq!(continue_rows[2]["ok"], true);
        assert_eq!(
            continue_rows[2]["result"]["results"][0]["text"],
            "warm receipt survives"
        );

        stop_worker(&data_dir);
        assert!(wait_for_pid_exit(pid, Duration::from_secs(10)));

        let get = |tenant_id: &str, chunk_id: &str| {
            memd_cmd()
                .current_dir(&unscoped_project)
                .arg("--data-dir")
                .arg(&data_dir)
                .args([
                    "--search-variant",
                    "bm25-only",
                    "get",
                    "--tenant-id",
                    tenant_id,
                    "--chunk-id",
                    chunk_id,
                ])
                .output()
                .expect("get warm structured write")
        };

        let call_get = get("call_tenant", call_chunk_id);
        assert!(call_get.status.success());
        let call_chunk: Value = serde_json::from_slice(&call_get.stdout).unwrap();
        assert_eq!(call_chunk["project_id"], "call_project");

        let batch_get = get("default", batch_chunk_id);
        assert!(batch_get.status.success());
        let batch_chunk: Value = serde_json::from_slice(&batch_get.stdout).unwrap();
        assert!(batch_chunk["project_id"].is_null());

        for chunk_id in [call_chunk_id, batch_chunk_id] {
            let worker_scope_get = get("worker_tenant", chunk_id);
            assert!(worker_scope_get.status.success());
            let worker_scope_chunk: Value =
                serde_json::from_slice(&worker_scope_get.stdout).unwrap();
            assert!(
                worker_scope_chunk.is_null(),
                "worker cwd scope captured client write {chunk_id}: {worker_scope_chunk}"
            );
        }

        drop(guard);
    }
}

#[cfg(unix)]
mod warm_socket_security {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use tempfile::tempdir;

    use super::warm_helpers::*;

    fn unix_socket_bind_or_skip(test_name: &str) -> bool {
        let dir = tempdir().unwrap();
        let probe = dir.path().join("probe.sock");
        match UnixListener::bind(&probe) {
            Ok(listener) => {
                drop(listener);
                true
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!(
                    "skipping {test_name}: unix socket bind is not permitted in this environment"
                );
                false
            }
            Err(err) => panic!("bind unix socket probe for {test_name}: {err}"),
        }
    }

    fn wait_for_socket(data_dir: &Path, timeout: Duration) -> PathBuf {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(socket) = warm_socket_files(data_dir).into_iter().next() {
                return socket;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "warm socket did not appear under {:?}; pid files: {:?}",
            data_dir.join("warm"),
            warm_pid_files(data_dir)
        );
    }

    #[test]
    fn warm_worker_socket_and_parent_are_private() {
        if !unix_socket_bind_or_skip("warm_worker_socket_and_parent_are_private") {
            return;
        }

        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, pid) = start_worker(&data_dir, &[]);
        let socket = wait_for_socket(&data_dir, Duration::from_secs(10));

        let socket_mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(socket_mode, 0o600, "socket mode for {:?}", socket);

        let parent = socket.parent().expect("socket parent");
        let parent_mode = std::fs::metadata(parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o700, "socket parent mode for {:?}", parent);

        stop_worker(&data_dir);
        assert!(wait_for_pid_exit(pid, Duration::from_secs(10)));
        drop(guard);
    }
}

#[cfg(unix)]
mod read_your_writes {
    use std::path::Path;
    use std::process::{Command, Output};
    use std::time::{Duration, Instant};

    use rusqlite::Connection;
    use serde_json::Value;
    use tempfile::tempdir;

    use super::warm_helpers::*;

    fn add_command(data_dir: &Path, warm: &str, text: &str) -> Command {
        let mut command = memd_cmd();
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
                "kind:note",
                "--text",
            ])
            .arg(text);
        command
    }

    fn search_required(data_dir: &Path, query: &str) -> Output {
        memd_cmd()
            .arg("--data-dir")
            .arg(data_dir)
            .args([
                "search",
                "--warm",
                "required",
                "--tenant-id",
                "t",
                "--query",
            ])
            .arg(query)
            .output()
            .expect("run memd search through worker")
    }

    fn assert_add_success(mut command: Command) {
        let output = command.output().expect("run memd add");
        assert!(
            output.status.success(),
            "add failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
    }

    fn assert_search_contains(data_dir: &Path, query: &str, token: &str) {
        let output = search_required(data_dir, query);
        assert!(
            output.status.success(),
            "search failed: stderr:\n{}\nstdout:\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(token),
            "search did not contain {token}:\n{stdout}"
        );
    }

    fn warm_status(data_dir: &Path) -> Value {
        let output = memd_cmd()
            .arg("--data-dir")
            .arg(data_dir)
            .args(["warm", "status"])
            .output()
            .expect("run memd warm status");
        assert!(
            output.status.success(),
            "warm status failed: stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("warm status JSON")
    }

    #[test]
    fn worker_add_is_immediately_searchable_via_worker() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, pid) = start_worker(&data_dir, &[]);
        let token = format!("ryw_worker_add_{}", nonce());

        let mut add = add_command(
            &data_dir,
            "required",
            &format!("read your writes token {token}"),
        );
        add.env("MEMD_WRITER_LOCK_TIMEOUT_MS", "1");
        assert_add_success(add);

        assert!(pid_is_running(pid), "worker pid {pid} stopped after add");
        assert_search_contains(&data_dir, &token, &token);

        let query = "kubernetes scheduling latency";
        let first_search = search_required(&data_dir, query);
        assert!(first_search.status.success());
        let marker = format!("ryw_cache_marker_{}", nonce());
        let mut add = add_command(
            &data_dir,
            "required",
            &format!("{query} cache invalidation marker {marker}"),
        );
        add.env("MEMD_WRITER_LOCK_TIMEOUT_MS", "1");
        assert_add_success(add);
        assert_search_contains(&data_dir, query, &marker);

        stop_worker(&data_dir);
        drop(guard);
    }

    #[test]
    fn direct_write_while_worker_down_is_visible_after_worker_cold_start() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let token = format!("ryw_direct_cold_start_{}", nonce());

        assert_add_success(add_command(
            &data_dir,
            "off",
            &format!("direct write before worker token {token}"),
        ));

        let (guard, _pid) = start_worker(&data_dir, &[]);
        assert_search_contains(&data_dir, &token, &token);

        stop_worker(&data_dir);
        drop(guard);
    }

    #[test]
    fn fifty_add_search_pairs_meet_latency_slo() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, _pid) = start_worker(&data_dir, &[]);

        let warmup = format!("ryw_warmup_{}", nonce());
        let mut warmup_add = add_command(&data_dir, "required", &format!("warmup token {warmup}"));
        warmup_add.env("MEMD_WRITER_LOCK_TIMEOUT_MS", "1");
        assert_add_success(warmup_add);
        assert_search_contains(&data_dir, &warmup, &warmup);

        let mut elapsed_ms = Vec::with_capacity(50);
        for _ in 0..50 {
            let token = format!("ryw_pair_{}", nonce());
            let mut add = add_command(
                &data_dir,
                "required",
                &format!("latency pair token {token}"),
            );
            add.env("MEMD_WRITER_LOCK_TIMEOUT_MS", "1");
            let started = Instant::now();
            assert_add_success(add);
            let output = search_required(&data_dir, &token);
            let elapsed = started.elapsed();
            assert!(output.status.success());
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains(&token),
                "search did not contain {token}:\n{stdout}"
            );
            elapsed_ms.push(elapsed.as_millis());
        }

        elapsed_ms.sort_unstable();
        let p50 = elapsed_ms[25];
        let p95 = elapsed_ms[47];
        println!(
            "ryw_add_to_searchable_ms p50={} p95={} min={} max={} n=50",
            p50, p95, elapsed_ms[0], elapsed_ms[49]
        );
        #[cfg(not(debug_assertions))]
        assert!(p95 < 1000, "p95 latency {p95}ms exceeds 1000ms");
        #[cfg(debug_assertions)]
        let _ = p95;

        stop_worker(&data_dir);
        drop(guard);
    }

    #[test]
    fn worker_probe_detects_external_sqlite_mutation() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let (guard, _pid) = start_worker(&data_dir, &[]);

        assert!(search_required(&data_dir, "probe baseline")
            .status
            .success());
        let status = warm_status(&data_dir);
        let probe = status
            .pointer("/result/ryw_probe")
            .expect("warm status result.ryw_probe");
        assert!(probe.get("checks").and_then(Value::as_u64).unwrap_or(0) >= 1);
        assert_eq!(
            probe
                .get("external_detected")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            0
        );

        let conn = Connection::open(data_dir.join("metadata.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS ryw_probe_external_test(x INTEGER)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO ryw_probe_external_test(x) VALUES (1)", [])
            .unwrap();
        drop(conn);

        assert!(search_required(&data_dir, "probe after external mutation")
            .status
            .success());
        let status = warm_status(&data_dir);
        let probe = status
            .pointer("/result/ryw_probe")
            .expect("warm status result.ryw_probe after mutation");
        assert!(
            probe
                .get("external_detected")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                >= 1
        );
        assert!(
            probe.get("repairs").and_then(Value::as_u64).unwrap_or(0) >= 1,
            "probe stats after mutation: {probe}"
        );

        stop_worker(&data_dir);
        drop(guard);
    }
}

#[cfg(unix)]
mod concurrent_writers {
    use std::process::Stdio;

    use serde_json::Value;
    use tempfile::tempdir;

    use super::warm_helpers::*;

    #[derive(Debug)]
    struct AcknowledgedWrite {
        writer: usize,
        round: usize,
        token: String,
    }

    #[test]
    fn concurrent_writer_storm_keeps_every_acknowledged_chunk_readable() {
        run_storm(false);
    }

    #[test]
    fn concurrent_writer_storm_routes_through_live_worker() {
        run_storm(true);
    }

    fn run_storm(route_via_worker: bool) {
        const WRITERS: usize = 8;
        const ROUNDS: usize = 3;

        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("memd_data");
        let nonce_val = nonce();
        let worker = if route_via_worker {
            Some(start_worker(&data_dir, &MINILM_ARGS))
        } else {
            None
        };
        let worker_pid = worker.as_ref().map(|(_, pid)| *pid);

        let mut acknowledged = Vec::new();
        let mut nonzero_add_stderr = Vec::new();

        for round in 0..ROUNDS {
            let mut children = Vec::with_capacity(WRITERS);

            for writer in 0..WRITERS {
                let token = format!("tokw{writer}r{round}n{nonce_val}");
                let text = format!("storm writer {writer} round {round} token {token}");
                let warm_mode = if route_via_worker { "required" } else { "off" };
                let lock_timeout = if route_via_worker { "1" } else { "120000" };
                let child = memd_cmd()
                    .arg("--data-dir")
                    .arg(&data_dir)
                    .env("MEMD_WRITER_LOCK_TIMEOUT_MS", lock_timeout)
                    .args(MINILM_ARGS)
                    .args([
                        "add",
                        "--warm",
                        warm_mode,
                        "--tenant-id",
                        "storm",
                        "--project-id",
                        "storm",
                        "--chunk-type",
                        "summary",
                        "--tags",
                        "kind:note",
                        "--text",
                    ])
                    .arg(text)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("spawn memd add");

                children.push((writer, token, child));
            }

            for (writer, token, child) in children {
                let output = child.wait_with_output().expect("wait for memd add");
                if output.status.success() {
                    acknowledged.push(AcknowledgedWrite {
                        writer,
                        round,
                        token,
                    });
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    let diagnostic = format!(
                        "writer={writer} round={round} status={} stderr={stderr}",
                        output.status
                    );
                    eprintln!("non-zero add exit: {diagnostic}");
                    nonzero_add_stderr.push(diagnostic);
                }
            }
        }

        if acknowledged.is_empty() {
            panic!(
                "no add command was acknowledged; non-zero stderr:\n{}",
                nonzero_add_stderr.join("\n")
            );
        }

        assert_eq!(
            acknowledged.len(),
            WRITERS * ROUNDS,
            "every writer round should be acknowledged after flock serialization; non-zero add exits: {}\nnon-zero add stderr:\n{}",
            nonzero_add_stderr.len(),
            nonzero_add_stderr.join("\n")
        );

        if let Some(pid) = worker_pid {
            assert!(pid_is_running(pid), "worker pid {pid} stopped during storm");
            assert_eq!(warm_pids(&data_dir).into_iter().next(), Some(pid));
        }

        let export = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .args(["export", "--tenant-id", "storm", "--format", "json"])
            .output()
            .expect("run memd export");
        assert!(
            export.status.success(),
            "export failed: stderr:\n{}",
            String::from_utf8_lossy(&export.stderr)
        );

        let export_stdout = String::from_utf8_lossy(&export.stdout).to_string();
        let (exported_chunk_count, exported_texts) =
            match serde_json::from_str::<Value>(&export_stdout) {
                Ok(Value::Array(chunks)) => {
                    let count = chunks.len();
                    let texts = chunks
                        .into_iter()
                        .filter_map(|chunk| {
                            chunk
                                .get("text")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .collect::<Vec<_>>();
                    (count, Some(texts))
                }
                Ok(_) => (0, Some(Vec::new())),
                Err(_) => (0, None),
            };

        let mut violations = Vec::new();
        for write in &acknowledged {
            let found = match &exported_texts {
                Some(texts) => texts.iter().any(|text| text.contains(&write.token)),
                None => export_stdout.contains(&write.token),
            };
            if !found {
                violations.push(format!(
                    "lost acknowledged write: writer={} round={} token={}",
                    write.writer, write.round, write.token
                ));
            }
        }

        let audit = memd_cmd()
            .arg("--data-dir")
            .arg(&data_dir)
            .args(["audit", "--tenant-id", "storm", "--format", "json"])
            .output()
            .expect("run memd audit");
        assert!(
            audit.status.success(),
            "audit failed: stderr:\n{}",
            String::from_utf8_lossy(&audit.stderr)
        );
        let audit_stdout = String::from_utf8_lossy(&audit.stdout);
        let unreadable = unreadable_active_chunks(&audit_stdout).unwrap_or_else(|| {
            panic!("audit output did not report unreadable_active_chunks:\n{audit_stdout}")
        });
        if unreadable > 0 {
            violations.push(format!(
                "audit unreadable_active_chunks = {unreadable} (want 0)"
            ));
        }

        assert!(
            violations.is_empty(),
            "concurrent writer storm corrupted acknowledged writes\nviolations:\n{}\nacknowledged: {} / {}\nexported chunk count: {}\nnon-zero add exits: {}\nnon-zero add stderr:\n{}",
            violations.join("\n"),
            acknowledged.len(),
            WRITERS * ROUNDS,
            exported_chunk_count,
            nonzero_add_stderr.len(),
            nonzero_add_stderr.join("\n")
        );
    }
}

mod warm_index_no_orphans {
    use std::fs::{self, File};
    use std::io::Write;

    use memd::index::{HnswConfig, HnswIndex};
    use memd::types::ChunkId;

    fn normalize(v: &mut [f32]) {
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in v.iter_mut() {
                *x /= norm;
            }
        }
    }

    #[test]
    fn loading_index_purges_legacy_orphan_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("warm_index");
        fs::create_dir_all(&path).unwrap();

        let config = HnswConfig {
            max_elements: 100,
            dimension: 4,
            ..Default::default()
        };
        {
            let index = HnswIndex::with_persistence(config.clone(), &path).unwrap();
            let mut emb = vec![1.0, 0.0, 0.0, 0.0];
            normalize(&mut emb);
            index.insert(&ChunkId::new(), &emb).unwrap();
            index.save().unwrap();
        }

        for n in [1645u32, 6302, 9776] {
            for ext in ["hnsw.graph", "hnsw.data"] {
                let p = path.join(format!("graph-{n}.{ext}"));
                let mut f = File::create(&p).unwrap();
                f.write_all(&[0u8; 1024]).unwrap();
            }
        }

        let _index = HnswIndex::with_persistence(config, &path).unwrap();

        for entry in fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !(name.starts_with("graph-") && name.contains(".hnsw.")),
                "orphan snapshot still present: {name}"
            );
        }
    }
}

mod read_only_store {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use memd::store::persistent::PersistentStore;
    use memd::{ChunkId, ChunkType, MemdError, MemoryChunk, ProjectId, Store, TenantId};

    use super::light_store_config;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FileSnapshot(BTreeMap<PathBuf, Option<u64>>);

    fn chunk(tenant: &TenantId, text: &str) -> MemoryChunk {
        MemoryChunk::new(tenant.clone(), text, ChunkType::Doc)
            .with_project(ProjectId::from("ro_project"))
    }

    fn remove_writer_lock(data_dir: &Path) {
        let path = data_dir.join(".writer.lock");
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!("remove {}: {err}", path.display()),
        }
    }

    fn snapshot_files(data_dir: &Path) -> FileSnapshot {
        let mut files = BTreeMap::new();
        collect_snapshot(data_dir, data_dir, &mut files);
        FileSnapshot(files)
    }

    fn collect_snapshot(root: &Path, path: &Path, files: &mut BTreeMap<PathBuf, Option<u64>>) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries {
            let entry = entry.expect("read dir entry");
            let path = entry.path();
            let file_type = entry.file_type().expect("entry file type");
            if file_type.is_dir() {
                collect_snapshot(root, &path, files);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with("-wal") || name.ends_with("-shm") {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .expect("relative path")
                .to_path_buf();
            let size = if name == "metadata.db" {
                None
            } else {
                Some(entry.metadata().expect("file metadata").len())
            };
            files.insert(rel, size);
        }
    }

    #[tokio::test]
    async fn read_only_open_missing_data_dir_returns_empty_without_creating_disk_state() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("missing_store");
        let tenant = TenantId::new("readonly_missing").unwrap();

        {
            let store = PersistentStore::open(light_store_config(&data_dir, true)).unwrap();
            assert!(store
                .search(&tenant, "anything", 10)
                .await
                .unwrap()
                .is_empty());
            assert!(store.list_chunks(&tenant, 10, 0).await.unwrap().is_empty());
        }

        assert!(
            !data_dir.exists(),
            "read-only open of missing data_dir must not create disk state"
        );
    }

    #[tokio::test]
    async fn read_only_store_suppresses_all_disk_mutations() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let tenant = TenantId::new("readonly").unwrap();

        let known_id = {
            let store = PersistentStore::open(light_store_config(&data_dir, false)).unwrap();
            let first = store
                .add(chunk(&tenant, "readonly alpha token"))
                .await
                .unwrap();
            store
                .add(chunk(&tenant, "readonly beta token"))
                .await
                .unwrap();
            store
                .add(chunk(&tenant, "readonly gamma token"))
                .await
                .unwrap();
            first
        };
        remove_writer_lock(&data_dir);
        let before = snapshot_files(&data_dir);
        assert!(!data_dir.join(".writer.lock").exists());

        {
            let store = PersistentStore::open(light_store_config(&data_dir, true)).unwrap();
            let got = store.get(&tenant, &known_id).await.unwrap();
            assert_eq!(
                got.as_ref().map(|c| c.text.as_str()),
                Some("readonly alpha token")
            );
            let results = store.search(&tenant, "beta", 10).await.unwrap();
            assert!(results.iter().any(|c| c.text.contains("beta")));
            assert_eq!(store.stats(&tenant).await.unwrap().active_chunks, 3);
            let err = store
                .add(chunk(&tenant, "readonly mutation should fail"))
                .await
                .unwrap_err();
            assert!(matches!(err, MemdError::ReadOnlyStore { .. }));
        }

        let after = snapshot_files(&data_dir);
        assert_eq!(before, after, "read-only open/read/drop mutated data_dir");
        assert!(!data_dir.join(".writer.lock").exists());
    }

    #[tokio::test]
    async fn read_only_open_serves_wal_pending_chunks() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let tenant = TenantId::new("wal_pending").unwrap();
        let unique = "wal pending unique visible token";

        let chunk_id: ChunkId = {
            let store = PersistentStore::open(light_store_config(&data_dir, false)).unwrap();
            store.add(chunk(&tenant, unique)).await.unwrap()
        };
        remove_writer_lock(&data_dir);
        let before = snapshot_files(&data_dir);

        {
            let store = PersistentStore::open(light_store_config(&data_dir, true)).unwrap();
            let got = store.get(&tenant, &chunk_id).await.unwrap();
            assert_eq!(got.as_ref().map(|c| c.text.as_str()), Some(unique));
            let listed = store.list_chunks(&tenant, 10, 0).await.unwrap();
            assert!(listed.iter().any(|c| c.chunk_id == chunk_id));
        }

        let after = snapshot_files(&data_dir);
        assert_eq!(before, after, "read-only WAL overlay read mutated data_dir");
    }

    #[tokio::test]
    async fn missing_tenant_dir_returns_empty_not_create() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("store");
        let tenant = TenantId::new("present").unwrap();
        let missing = TenantId::new("missing_tenant").unwrap();

        {
            let store = PersistentStore::open(light_store_config(&data_dir, false)).unwrap();
            store
                .add(chunk(&tenant, "present tenant data"))
                .await
                .unwrap();
        }
        remove_writer_lock(&data_dir);
        let before = snapshot_files(&data_dir);

        {
            let store = PersistentStore::open(light_store_config(&data_dir, true)).unwrap();
            assert!(store
                .search(&missing, "anything", 10)
                .await
                .unwrap()
                .is_empty());
            assert!(store.list_chunks(&missing, 10, 0).await.unwrap().is_empty());
            let stats = store.stats(&missing).await.unwrap();
            assert_eq!(stats.active_chunks, 0);
            assert_eq!(stats.total_chunks, 0);
        }

        let after = snapshot_files(&data_dir);
        assert_eq!(before, after);
        assert!(!data_dir.join("tenants").join(missing.as_str()).exists());
    }

    #[cfg(unix)]
    mod cli_reads {
        use std::collections::BTreeMap;
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};
        use std::process::{Command, Output};

        use memd::experience::{
            record, record_check, CheckReceipt, ConditionalLesson, ExperienceContext,
            LessonApplicability, LessonVisibility, RecordEvent, SourceFingerprint,
            SourceFingerprintCoverage,
        };
        use memd::store::persistent::PersistentStore;
        use memd::task_memory::ExecutionContext;
        use memd::{ProjectId, TenantId};
        use serde_json::Value;
        use sha2::{Digest, Sha256};

        use super::super::light_store_config;

        const TENANT: &str = "cli_readonly";
        const PROJECT: &str = "cli_readonly_project";
        const START_MS: i64 = 1_800_000_000_000;

        struct ReadOnlyTree {
            root: PathBuf,
        }

        impl ReadOnlyTree {
            fn new(root: &Path) -> Option<Self> {
                set_write_bits(root, false);
                let probe = root.join("write-probe");
                if std::fs::File::create(&probe).is_ok() {
                    let _ = std::fs::remove_file(probe);
                    set_write_bits(root, true);
                    return None;
                }
                Some(Self {
                    root: root.to_path_buf(),
                })
            }
        }

        impl Drop for ReadOnlyTree {
            fn drop(&mut self) {
                set_write_bits(&self.root, true);
            }
        }

        fn set_write_bits(path: &Path, writable: bool) {
            let metadata = std::fs::symlink_metadata(path).expect("stat");
            if metadata.file_type().is_symlink() {
                return;
            }
            let mode = metadata.permissions().mode();
            let mode = if writable {
                mode | 0o200
            } else {
                mode & !0o222
            };
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
            if metadata.is_dir() {
                for entry in std::fs::read_dir(path).expect("read dir") {
                    set_write_bits(&entry.expect("entry").path(), writable);
                }
            }
        }

        fn snapshot_bytes(root: &Path) -> BTreeMap<PathBuf, String> {
            fn walk(root: &Path, path: &Path, out: &mut BTreeMap<PathBuf, String>) {
                for entry in std::fs::read_dir(path).expect("read dir") {
                    let path = entry.expect("entry").path();
                    let relative = path.strip_prefix(root).unwrap().to_path_buf();
                    if path.is_dir() {
                        out.insert(relative, "<dir>".to_string());
                        walk(root, &path, out);
                    } else {
                        let bytes = std::fs::read(&path).expect("read file");
                        out.insert(relative, format!("{:x}", Sha256::digest(bytes)));
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(root, root, &mut out);
            out
        }

        fn memd(data_dir: &Path) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_memd"));
            command
                .env("MEMD_EMBED_DEVICE", "cpu")
                .env_remove("MEMD_WARM_ALLOW_EPHEMERAL")
                .arg("--data-dir")
                .arg(data_dir)
                .args(["--search-variant", "bm25-only"]);
            command
        }

        fn success(mut command: Command, label: &str) -> Output {
            let output = command.output().expect(label);
            assert!(
                output.status.success(),
                "{label} failed\nstderr:\n{}\nstdout:\n{}",
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout)
            );
            output
        }

        fn success_quietly(command: Command, label: &str) -> Output {
            let output = success(command, label);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.contains("warm worker"),
                "{label} warned about the warm worker:\n{stderr}"
            );
            output
        }

        fn stdout_of(output: &Output) -> String {
            String::from_utf8(output.stdout.clone()).expect("UTF-8 stdout")
        }

        fn add_chunk(data_dir: &Path, text: &str) {
            let mut command = memd(data_dir);
            command
                .args(["add", "--tenant-id", TENANT, "--project-id", PROJECT])
                .args(["--chunk-type", "doc", "--warm", "off", "--text", text]);
            success(command, "add chunk");
        }

        fn context(time: i64) -> ExperienceContext {
            ExperienceContext {
                tenant_id: TenantId::new(TENANT).unwrap(),
                project_id: ProjectId::from(PROJECT),
                agent_id: Some("read-only-test".to_string()),
                session_id: Some("session-ro".to_string()),
                observed_at_ms: Some(time),
                provenance: Default::default(),
            }
        }

        fn receipt(attempt_id: &str) -> CheckReceipt {
            let fingerprint = SourceFingerprint {
                sha256: "c".repeat(64),
                coverage: SourceFingerprintCoverage::TrackedRepository,
            };
            CheckReceipt {
                attempt_id: attempt_id.to_string(),
                cwd: "/tmp/project".to_string(),
                argv: vec!["cargo".to_string(), "check".to_string()],
                started_at_ms: START_MS + 2,
                finished_at_ms: START_MS + 3,
                timed_out: false,
                exit_code: Some(0),
                stdout_sha256: Some("a".repeat(64)),
                stderr_sha256: Some("b".repeat(64)),
                source_before: Some(fingerprint.clone()),
                source_after: Some(fingerprint),
                execution: ExecutionContext::default(),
            }
        }

        async fn record_case(store: &PersistentStore) -> String {
            let problem = record(
                store,
                context(START_MS),
                RecordEvent::Problem {
                    description: "cargo registry index is read-only".to_string(),
                    symptom_terms: vec!["cargo registry read-only".to_string()],
                },
            )
            .await
            .unwrap();
            let attempt = record(
                store,
                context(START_MS + 1),
                RecordEvent::Attempt {
                    problem_id: problem.artifact_id.clone(),
                    previous_attempt_id: None,
                    action: "set CARGO_HOME to a writable directory".to_string(),
                },
            )
            .await
            .unwrap();
            let check = record_check(store, context(START_MS + 4), receipt(&attempt.artifact_id))
                .await
                .unwrap();
            record(
                store,
                context(START_MS + 5),
                RecordEvent::Lesson(ConditionalLesson {
                    problem_id: problem.artifact_id.clone(),
                    supporting_check_id: check.artifact_id,
                    guidance: "set CARGO_HOME to a writable directory".to_string(),
                    symptom_terms: vec!["cargo registry read-only".to_string()],
                    applicability: LessonApplicability {
                        tool: Some("cargo".to_string()),
                        ..Default::default()
                    },
                    visibility: LessonVisibility::Shared,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
            problem.artifact_id
        }

        fn assert_reads_leave_store_untouched(data_dir: &Path, problem_id: &str) {
            let Some(_read_only) = ReadOnlyTree::new(data_dir) else {
                eprintln!("skipping: running as root, chmod cannot make the store read-only");
                return;
            };
            let before = snapshot_bytes(data_dir);

            let mut search = memd(data_dir);
            search.args(["search", "--tenant-id", TENANT, "--project-id", PROJECT]);
            search.args(["--k", "3", "readonly alpha"]);
            let output = success_quietly(search, "search");
            assert!(stdout_of(&output).contains("readonly alpha token"));

            let mut agent_context = memd(data_dir);
            agent_context.args([
                "agent-context",
                "--tenant-id",
                TENANT,
                "--project-id",
                PROJECT,
            ]);
            agent_context.args(["--query", "readonly alpha"]);
            let output = success_quietly(agent_context, "agent-context");
            assert!(stdout_of(&output).contains("readonly alpha token"));

            let experience = |args: &[&str]| {
                let mut command = memd(data_dir);
                command.args(["experience", "--tenant-id", TENANT, "--project-id", PROJECT]);
                command.args(args);
                command
            };
            let output = success_quietly(
                experience(&["find", "cargo registry read-only", "--tool", "cargo"]),
                "experience find",
            );
            let found: Value = serde_json::from_str(&stdout_of(&output)).expect("find JSON");
            assert_eq!(found["status"], "matches", "{found}");
            assert!(found.to_string().contains(problem_id));

            let output = success_quietly(experience(&["get", problem_id]), "experience get");
            let case: Value = serde_json::from_str(&stdout_of(&output)).expect("get JSON");
            assert_eq!(case["problem"]["artifact_id"], problem_id);

            let output = success_quietly(experience(&["export", problem_id]), "experience export");
            let bundle: Value = serde_json::from_str(&stdout_of(&output)).expect("export JSON");
            assert_eq!(bundle["format"], "memd-experience");

            assert_eq!(
                before,
                snapshot_bytes(data_dir),
                "read commands changed files under the data dir"
            );
        }

        async fn populated_store(data_dir: &Path) -> String {
            add_chunk(data_dir, "readonly alpha token");
            let store = PersistentStore::open(light_store_config(data_dir, false)).unwrap();
            record_case(&store).await
        }

        #[tokio::test]
        async fn cli_reads_work_on_unwritable_dir_with_sidecars_left_by_exited_writers() {
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join("store");
            let problem_id = populated_store(&data_dir).await;
            assert_reads_leave_store_untouched(&data_dir, &problem_id);
        }

        #[tokio::test]
        async fn cli_reads_work_on_unwritable_dir_without_wal_sidecars() {
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join("store");
            let problem_id = populated_store(&data_dir).await;
            let connection = rusqlite::Connection::open(data_dir.join("metadata.db")).unwrap();
            connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
            drop(connection);
            for sidecar in ["metadata.db-wal", "metadata.db-shm"] {
                let _ = std::fs::remove_file(data_dir.join(sidecar));
            }
            assert_reads_leave_store_untouched(&data_dir, &problem_id);
            assert!(!data_dir.join("metadata.db-wal").exists());
            assert!(!data_dir.join("metadata.db-shm").exists());
        }

        #[tokio::test]
        async fn cli_reads_see_wal_content_of_a_live_writer_on_unwritable_dir() {
            let tmp = tempfile::tempdir().unwrap();
            let data_dir = tmp.path().join("store");
            add_chunk(&data_dir, "readonly alpha token");
            let store = PersistentStore::open(light_store_config(&data_dir, false)).unwrap();
            let problem_id = record_case(&store).await;
            assert!(
                std::fs::metadata(data_dir.join("metadata.db-wal")).is_ok_and(|m| m.len() > 0),
                "the live writer must hold uncheckpointed WAL content"
            );
            assert_reads_leave_store_untouched(&data_dir, &problem_id);
            drop(store);
        }
    }
}
