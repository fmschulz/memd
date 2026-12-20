//! `memd session-start` — invoked from the Claude Code / Codex
//! SessionStart hook (Phase 2).
//!
//! Reconciles stale consolidation runs, refreshes `memory.md`
//! synchronously, then starts detached background consolidation when
//! enough chunks have accumulated. It does not block on an LLM call.
//!
//! When the project has no `.memd/project_scope.json`, the command
//! auto-creates one using sensible defaults (USER as tenant, repo
//! basename as project) so automatic startup does not require a per-repo
//! `memd init`. Inside a repository, a subdirectory uses the nearest scope up
//! to the repository root, and a missing scope is created at that root. Opt
//! out by setting `MEMD_AUTO_SCOPE=0` or dropping a `.memd-skip` file in the
//! repo root.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{json, Value};

use super::args::{NativeHookHarness, ProjectScopeConfig};
use super::consolidate::{dirty_region_size, run_consolidate, ConsolidateOptions, MIN_REGION};
use super::memory_md::{read_project_scope, refresh_memory_md_with_health, MemoryMdOptions};
use super::paths::absolutize_project_dir;
use super::provenance::capture_execution_context;
use crate::store::metadata::{DigestScope, MetadataStore};

use super::scope::{
    canonical_home, enclosing_repository, foreign_scope_entry, is_unsafe_scope_root,
    owned_by_current_user, trusted_main_checkout, Owns, Repository,
};
use crate::error::{MemdError, Result};
use crate::store::{Store, TenantManager};
use crate::task_memory::ExecutionContext;
use crate::types::{ProjectId, TenantId};

/// Maximum length of an auto-derived `tenant_id` or `project_id`. Both
/// are written into directory names downstream, so we keep them short.
const MAX_AUTO_ID_LEN: usize = 64;
const MAX_NATIVE_HOOK_BYTES: u64 = 64 * 1024;

#[derive(Debug, Deserialize)]
struct NativeHookPayload {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    parent_agent_id: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

/// Options for the `session-start` subcommand.
#[derive(Debug, Clone)]
pub(super) struct SessionStartOptions {
    pub(super) project_dir: PathBuf,
}

/// Resolved inputs for the auto-scope decision. Extracted so unit
/// tests can drive the logic without mutating process env.
#[derive(Clone)]
pub(super) struct AutoScopeInputs {
    /// Default tenant id to assign when scope is auto-created. Comes
    /// from `MEMD_DEFAULT_TENANT`, then `USER`, then "default".
    pub(super) default_tenant: String,
    /// When false, auto-scope is suppressed and the caller should
    /// behave as before (no-op on missing scope).
    pub(super) enabled: bool,
    /// When false, session-start counts dirty chunks but never starts a
    /// background consolidation. Tests set this so they cannot spawn a
    /// model process.
    pub(super) consolidate: bool,
    /// Tells whether the current user owns a path. A repository and a scope
    /// directory that another user owns are not trusted. Tests pass their own
    /// rule, because a test cannot change the owner of a file.
    pub(super) owns: Arc<Owns>,
    /// The canonical home directory, when it resolves. It is never a scope
    /// root, and its scope serves a folder below it only for reads. Tests pass
    /// a home of their own, because a test must not change the environment.
    pub(super) home: Option<PathBuf>,
}

impl AutoScopeInputs {
    /// Read inputs from the process environment.
    ///
    /// `default_tenant` precedence: `MEMD_DEFAULT_TENANT` → `USER` →
    /// `"default"`. Each raw value is trimmed and sanitised (see
    /// `sanitize_id`) so a username with spaces or punctuation
    /// (`"felix-schulz"`, `"  alice  "`) yields a tenant id that
    /// `TenantId::validate` will accept. If sanitisation produces an
    /// id the validator still rejects, falls back to `"default"`.
    pub(super) fn from_env() -> Self {
        let raw_tenant = std::env::var("MEMD_DEFAULT_TENANT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("USER")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "default".to_string());
        let sanitized = sanitize_id(&raw_tenant, "default");
        // `sanitize_id` only produces alnum+`_`, which `TenantId`
        // always accepts. Guarded anyway so a future validator change
        // (e.g. min-length) doesn't silently write an invalid id.
        let default_tenant = if TenantId::validate(&sanitized).is_ok() {
            sanitized
        } else {
            "default".to_string()
        };
        let enabled = std::env::var("MEMD_AUTO_SCOPE")
            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(true);
        Self {
            default_tenant,
            enabled,
            consolidate: true,
            owns: Arc::new(owned_by_current_user),
            home: canonical_home(),
        }
    }
}

/// Run the session-start routine. When `.memd/project_scope.json` is
/// missing, this auto-creates one using `inputs.default_tenant` and
/// the basename of `project_dir` (unless suppressed by env or a
/// `.memd-skip` file). After scope exists, refreshes `memory.md` and
/// optionally spawns a background consolidation.
pub(super) async fn run_session_start<S: Store>(
    store: &S,
    options: SessionStartOptions,
    execution_context: Option<ExecutionContext>,
) -> Result<Value> {
    let mut result = run_session_start_inner(store, options, AutoScopeInputs::from_env()).await?;
    if let Some(execution_context) = execution_context {
        let result_object = result.as_object_mut().ok_or_else(|| {
            MemdError::ProtocolError("session-start result must be a JSON object".to_string())
        })?;
        result_object.insert(
            "execution_context".to_string(),
            serde_json::to_value(execution_context)?,
        );
    }
    Ok(result)
}

pub(super) fn read_native_hook_context(
    harness: NativeHookHarness,
    project_dir: &Path,
) -> Result<ExecutionContext> {
    let stdin = std::io::stdin();
    parse_native_hook_context(harness, stdin.lock(), project_dir)
}

pub(super) fn native_hook_project_dir(requested: &Path, context: &ExecutionContext) -> PathBuf {
    if requested != Path::new(".") {
        return requested.to_path_buf();
    }
    context
        .cwd
        .as_deref()
        .filter(|cwd| !cwd.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| requested.to_path_buf())
}

fn parse_native_hook_context(
    harness: NativeHookHarness,
    reader: impl Read,
    project_dir: &Path,
) -> Result<ExecutionContext> {
    let payload = read_bounded_hook_payload(reader)?;
    let payload: NativeHookPayload = serde_json::from_slice(&payload)?;
    let cwd = nonempty(payload.cwd)
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                project_dir.join(path)
            }
        })
        .unwrap_or_else(|| project_dir.to_path_buf());
    let mut context = capture_execution_context(&cwd);
    let harness_name = match harness {
        NativeHookHarness::Claude => "claude",
        NativeHookHarness::Codex => "codex",
    };
    if context.harness.as_deref() != Some(harness_name) {
        context.native_session_id = None;
        context.native_thread_id = None;
    }
    context.harness = Some(harness_name.to_string());
    if let Some(model) = nonempty(payload.model) {
        context.model = Some(model);
    }
    if let Some(agent_id) = nonempty(payload.agent_id) {
        context.native_agent_id = Some(agent_id);
    }
    if let Some(parent_id) = nonempty(payload.parent_agent_id) {
        context.native_parent_id = Some(parent_id);
    }
    if let Some(session_id) = nonempty(payload.session_id) {
        context.native_session_id = Some(session_id);
    }
    if let Some(thread_id) = nonempty(payload.thread_id) {
        context.native_thread_id = Some(thread_id);
    }
    Ok(context)
}

fn read_bounded_hook_payload(reader: impl Read) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    reader
        .take(MAX_NATIVE_HOOK_BYTES + 1)
        .read_to_end(&mut payload)?;
    if payload.len() as u64 > MAX_NATIVE_HOOK_BYTES {
        return Err(MemdError::ValidationError(format!(
            "native hook payload exceeds {MAX_NATIVE_HOOK_BYTES} bytes"
        )));
    }
    Ok(payload)
}

fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(super) async fn run_session_start_inner<S: Store>(
    store: &S,
    options: SessionStartOptions,
    auto_inputs: AutoScopeInputs,
) -> Result<Value> {
    let project_dir = absolutize_project_dir(&options.project_dir)?;

    // The marker disables all startup work, including refresh and recovery,
    // even when this repository was initialized previously.
    if project_dir.join(".memd-skip").exists() {
        return Ok(json!({ "skipped": "memd_skip_present" }));
    }

    // A `.memd-skip` marker at the repository root opts out the whole
    // repository, whatever scope files its subdirectories hold.
    let repository = locate_repository(
        &project_dir,
        auto_inputs.home.as_deref(),
        auto_inputs.owns.as_ref(),
    );
    if repository.as_ref().is_some_and(Repository::opted_out) {
        return Ok(json!({ "skipped": "memd_skip_present" }));
    }

    // Inside a repository, its scope covers this directory, as it does for
    // every other command. A repository without a scope gets one at its root,
    // never one per subdirectory. `scope_dir` is the directory that owns the
    // scope; `id_source` names the project when a scope has to be created.
    //
    // Nothing is written yet. A missing scope is only planned: the tenant and
    // project that would be created are derived, and the files follow once the
    // project has stored content.
    let mut scope_dir: PathBuf;
    let (tenant_id, project_id, new_scope) =
        match look_up_scope(&project_dir, repository.as_ref(), auto_inputs.owns.as_ref()) {
            ScopeLookup::Found {
                scope_dir: found_dir,
                ids: (tenant_id, project_id),
            } => {
                scope_dir = found_dir;
                (tenant_id, project_id, None)
            }
            ScopeLookup::Missing {
                scope_dir: new_dir,
                id_source,
            } => match plan_new_scope(&new_dir, &id_source, &auto_inputs)? {
                Ok(plan) => {
                    scope_dir = new_dir;
                    (
                        plan.tenant_id.clone(),
                        Some(plan.project_id.clone()),
                        Some(plan),
                    )
                }
                Err(skipped) => return Ok(skipped_response(&skipped)),
            },
            ScopeLookup::Invalid { path, error } => {
                return Ok(invalid_scope_response(&path, &error));
            }
        };

    // Reconcile staged candidates before generating agent-facing context.
    // Recovery is intentionally a session-start stage rather than a store-open
    // side effect. Session-start itself opens a short-lived writer when its
    // main store handle is read-only, preserving the writer-lock invariant.
    let consolidation_recovery = if let Some(persistent) = store.as_persistent() {
        let recovery_result = if persistent.is_read_only() {
            match persistent.open_consolidation_recovery_writer() {
                Ok(writer) => {
                    crate::consolidate::service::recover_consolidation_runs(&writer, 100).await
                }
                Err(error) => Err(error),
            }
        } else {
            crate::consolidate::service::recover_consolidation_runs(persistent, 100).await
        };
        match recovery_result {
            Ok(recovery) => {
                let mut index_refresh_errors = Vec::new();
                if persistent.is_read_only() {
                    let mut by_tenant = BTreeMap::<String, (TenantId, Vec<_>)>::new();
                    for (promoted_tenant, chunk_id) in &recovery.promoted_chunks {
                        by_tenant
                            .entry(promoted_tenant.to_string())
                            .or_insert_with(|| (promoted_tenant.clone(), Vec::new()))
                            .1
                            .push(chunk_id.clone());
                    }
                    for (_, (promoted_tenant, chunk_ids)) in by_tenant {
                        if let Err(error) = persistent
                            .refresh_promoted_chunks_in_memory(&promoted_tenant, &chunk_ids)
                            .await
                        {
                            index_refresh_errors.push(error.to_string());
                        }
                    }
                }
                json!({
                    "inspected": recovery.inspected,
                    "committed": recovery.committed,
                    "rolled_back": recovery.rolled_back,
                    "rejected": recovery.rejected,
                    "failed_recoverable": recovery.failed_recoverable,
                    "index_refresh_errors": index_refresh_errors,
                })
            }
            Err(error) => json!({ "error": error.to_string() }),
        }
    } else {
        json!({ "skipped": "non_persistent_store" })
    };

    // Files exist only for a project that has content. An empty project gets
    // no scope, no `.memd` directory and no `memory.md`; an existing
    // `memory.md` stays as it is.
    if !project_has_content(store, &tenant_id, project_id.as_deref()).await? {
        let mut skipped = json!({
            "skipped": "no_stored_facts",
            "tenant_id": tenant_id,
            "project_id": project_id,
            "consolidation_recovery": consolidation_recovery,
        });
        if new_scope.is_none() {
            skipped["scope_dir"] = json!(scope_dir);
        }
        return Ok(skipped);
    }

    // Create a planned scope now. If another startup published it after our
    // read, its file stays untouched and we validate the winner. A repository
    // root that cannot be written must not fail the session: the scope then
    // goes to the session directory, still named after the repository.
    let mut auto_scoped = false;
    let (tenant_id, project_id) = match new_scope {
        None => (tenant_id, project_id),
        Some(plan) => {
            let (outcome, written_dir) = write_scope_with_fallback(
                &plan,
                &scope_dir,
                &project_dir,
                auto_inputs.owns.as_ref(),
            )?;
            if outcome == AutoScopeOutcome::SkippedNotOwner {
                return Ok(skipped_response(&outcome));
            }
            scope_dir = written_dir;
            auto_scoped = outcome == AutoScopeOutcome::Created;
            match read_scope_at(&scope_dir, auto_inputs.owns.as_ref()) {
                Ok(Some(ids)) => ids,
                Ok(None) => return Ok(json!({ "skipped": "no_scope" })),
                Err(invalid) => return Ok(invalid_scope_response(&invalid.0, &invalid.1)),
            }
        }
    };

    // 1. Refresh memory.md synchronously.
    // The persistent store already carries the resolved data directory. Build
    // the lightweight manager from that exact path so session-start sees the
    // same central health and exposure ledgers as `memd memory-md`.
    let tenant_manager = store
        .as_persistent()
        .map(|persistent| TenantManager::new(persistent.data_dir().to_path_buf()));
    let memory_md = refresh_memory_md_with_health(
        store,
        tenant_manager.as_ref(),
        MemoryMdOptions {
            tenant_id: Some(tenant_id.clone()),
            project_id: project_id.clone(),
            project_dir: project_dir.clone(),
            output: PathBuf::from("memory.md"),
            project_limit: 10,
            // Machine-wide takeaways are capped by default so they
            // cannot dominate project startup context.
            global_limit: 2,
            lesson_limit: 3,
            host: super::provenance::origin_host(),
            candidate_k: 40,
            explain_output: None,
            // A session below its repository's root shows the repository's
            // facts, so the repo-novelty gate reads that checkout's docs.
            repo_dir: repo_dir_for(&project_dir, repository.as_ref()),
        },
    )
    .await?;

    // 2. If enough dirty chunks have accumulated, spawn a detached
    //    background consolidation. The scope directory owns the consolidation
    //    watermark, so one repository has one watermark whichever directory
    //    starts the session. Counting failures are non-fatal: session-start
    //    must never block or fail the session.
    let dirty = dirty_region_size(
        store,
        &scope_dir,
        Some(tenant_id.clone()),
        project_id.clone(),
    )
    .await
    .unwrap_or(0);

    // The background child runs with stdio nulled, so a missing CLI
    // backend would fail invisibly. Preflight the selector here and
    // skip the spawn (with a reason) when no backend is available.
    let mut consolidation_spawned = false;
    let mut skip_reason: Option<String> = None;
    if dirty >= MIN_REGION && auto_inputs.consolidate {
        match crate::consolidate::select::select_consolidator() {
            Ok(_) => {
                let spawn = run_consolidate(
                    store,
                    ConsolidateOptions {
                        tenant_id: Some(tenant_id),
                        project_id,
                        project_dir: scope_dir.clone(),
                        max_region: 50,
                        dry_run: false,
                        background: true,
                        force: false,
                        promote: false,
                        legacy_immediate: false,
                    },
                )
                .await;
                // A contended scope returns Ok with a "skipped" reason and no
                // child, so success alone does not mean one was started.
                consolidation_spawned = spawn
                    .as_ref()
                    .ok()
                    .and_then(|v| v.get("spawned_background").and_then(Value::as_bool))
                    .unwrap_or(false);
                if !consolidation_spawned {
                    skip_reason = match spawn.as_ref() {
                        Ok(value) => value
                            .get("skipped")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        // Reported rather than dropped: the spawn now resolves
                        // scope and takes locks in the parent, so a failure here
                        // is a real condition and used to surface as a silent
                        // "nothing happened".
                        Err(e) => Some(format!("spawn failed: {e}")),
                    };
                }
            }
            Err(e) => {
                skip_reason = Some(format!("no consolidator backend: {e}"));
            }
        }
    }

    let mut result = json!({
        "memory_md": memory_md,
        "dirty_count": dirty,
        "consolidation_spawned": consolidation_spawned,
        "consolidation_skipped": skip_reason,
        "auto_scoped": auto_scoped,
        "consolidation_recovery": consolidation_recovery,
    });
    if scope_dir != project_dir {
        result["scope_dir"] = json!(scope_dir);
    }
    Ok(result)
}

/// Tenant and project of a scope.
type ScopeIds = (String, Option<String>);

/// Read the scope that `dir` holds: `.memd/project_scope.json` first, then a
/// valid legacy `.memd/config.json`. A `.memd` directory or file that the
/// current user does not own counts as missing. An invalid or unreadable file
/// is an error that carries its path (boxed to keep the `Result` small).
fn read_scope_at(
    dir: &Path,
    owns: &Owns,
) -> std::result::Result<Option<ScopeIds>, Box<(PathBuf, MemdError)>> {
    let scope_path = dir.join(".memd/project_scope.json");
    if let Some(scope) =
        validated_project_scope(dir, owns).map_err(|error| Box::new((scope_path, error)))?
    {
        return Ok(Some((scope.tenant_id, scope.project_id)));
    }
    if foreign_scope_entry(dir, "config.json", owns).is_some() {
        return Ok(None);
    }
    let legacy_path = dir.join(".memd/config.json");
    read_legacy_scope(&legacy_path).map_err(|error| Box::new((legacy_path, error)))
}

fn validated_project_scope(project_dir: &Path, owns: &Owns) -> Result<Option<ProjectScopeConfig>> {
    let scope = read_project_scope(project_dir, owns)?;
    if let Some(scope) = &scope {
        TenantId::validate(&scope.tenant_id)?;
        ProjectId::validate_opt(scope.project_id.as_deref())?;
    }
    Ok(scope)
}

#[derive(Deserialize)]
struct LegacyScopeConfig {
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
}

fn read_legacy_scope(path: &Path) -> Result<Option<(String, Option<String>)>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None)
                }
                Ok(_) => {
                    return Err(crate::error::MemdError::ValidationError(format!(
                        "unable to read {}: {error}",
                        path.display()
                    )))
                }
                Err(metadata_error) => {
                    return Err(crate::error::MemdError::ValidationError(format!(
                        "unable to inspect {} after read failure ({error}): {metadata_error}",
                        path.display()
                    )))
                }
            }
        }
        Err(error) => {
            return Err(crate::error::MemdError::ValidationError(format!(
                "unable to read {}: {error}",
                path.display()
            )))
        }
    };
    let scope: LegacyScopeConfig = serde_json::from_str(&text).map_err(|error| {
        crate::error::MemdError::ValidationError(format!(
            "failed to parse {}: {error}",
            path.display()
        ))
    })?;
    if scope.tenant_id.is_none() && scope.project_id.is_none() {
        return Ok(None);
    }
    let tenant_id = scope.tenant_id.ok_or_else(|| {
        crate::error::MemdError::ValidationError(format!("{} is missing tenant_id", path.display()))
    })?;
    TenantId::validate(&tenant_id)?;
    ProjectId::validate_opt(scope.project_id.as_deref())?;
    Ok(Some((tenant_id, scope.project_id)))
}

fn invalid_scope_response(path: &Path, error: &crate::error::MemdError) -> Value {
    json!({
        "skipped": "invalid_project_scope",
        "project_scope": path,
        "diagnostic": format!(
            "existing scope file was preserved because it is invalid or unreadable: {error}"
        ),
    })
}

/// Outcome of the auto-scope attempt when no scope file is present.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AutoScopeOutcome {
    Created,
    AlreadyExists,
    SkippedDisabled,
    SkippedMarker,
    SkippedUnsafeRoot,
    SkippedNotOwner,
}

/// Create a minimal `.memd/project_scope.json` in `scope_dir` for a repo that
/// has no scope yet. The project is named after `id_source`, which is
/// `scope_dir` itself unless the scope has to live elsewhere than the
/// repository it names. Honors `MEMD_AUTO_SCOPE=0` and a `.memd-skip` opt-out
/// marker. Writes ONLY `project_scope.json` (not the full `memd init`
/// payload) — implicit hooks should never touch `AGENTS.md` /
/// `CLAUDE.md` or write tenant guardrails on the user's behalf.
///
/// The file appears complete or not at all: several sessions can start in one
/// repository at once, and a reader must never see a half-written scope.
#[cfg(test)]
fn maybe_auto_create_scope(
    scope_dir: &Path,
    id_source: &Path,
    inputs: &AutoScopeInputs,
) -> Result<AutoScopeOutcome> {
    match plan_new_scope(scope_dir, id_source, inputs)? {
        Ok(plan) => plan.write(scope_dir, inputs.owns.as_ref()),
        Err(skipped) => Ok(skipped),
    }
}

/// A scope that session-start or a first write may create: nothing is on disk
/// yet.
#[derive(Debug)]
struct NewScope {
    tenant_id: String,
    project_id: String,
}

impl NewScope {
    /// Publish the scope file in `dir/.memd`, whole or not at all. Nothing is
    /// written, and the outcome is `SkippedNotOwner`, when the current user
    /// does not own `dir`, or an existing `.memd` there is another user's or a
    /// symlink: a write would go into a place the user does not control.
    fn write(&self, dir: &Path, owns: &Owns) -> Result<AutoScopeOutcome> {
        if !owns(dir) || foreign_scope_entry(dir, "project_scope.json", owns).is_some() {
            return Ok(AutoScopeOutcome::SkippedNotOwner);
        }
        let scope = ProjectScopeConfig {
            tenant_id: self.tenant_id.clone(),
            project_id: Some(self.project_id.clone()),
            interface: "cli".to_string(),
            cli_command: "memd".to_string(),
            agent_context_output: ".memd/context.md".to_string(),
            project_dir: dir.display().to_string(),
        };
        let memd_dir = dir.join(".memd");
        std::fs::create_dir_all(&memd_dir)?;
        let serialized = format!("{}\n", serde_json::to_string_pretty(&scope)?);
        publish_new_file(&memd_dir, "project_scope.json", serialized.as_bytes())
    }
}

/// Decide whether a scope may be created in `scope_dir`, and derive it, without
/// writing anything. The refusal is a `Skipped*` outcome: auto-scope is off,
/// a `.memd-skip` marker is present, `scope_dir` is an unsafe root, or the
/// current user does not own `scope_dir`.
fn plan_new_scope(
    scope_dir: &Path,
    id_source: &Path,
    inputs: &AutoScopeInputs,
) -> Result<std::result::Result<NewScope, AutoScopeOutcome>> {
    if !inputs.enabled {
        return Ok(Err(AutoScopeOutcome::SkippedDisabled));
    }
    if scope_dir.join(".memd-skip").exists() {
        return Ok(Err(AutoScopeOutcome::SkippedMarker));
    }

    // Compare canonical paths so aliases such as ~/repo/.. and symlinks
    // cannot create an implicit scope for every descendant of home or /.
    let canonical = scope_dir.canonicalize()?;
    if is_unsafe_scope_root(&canonical, inputs.home.as_deref()) {
        return Ok(Err(AutoScopeOutcome::SkippedUnsafeRoot));
    }
    // A directory that another user owns (such as /tmp) must not get a scope
    // that covers a project of someone else.
    if !(inputs.owns)(&canonical) {
        return Ok(Err(AutoScopeOutcome::SkippedNotOwner));
    }

    Ok(Ok(NewScope {
        tenant_id: inputs.default_tenant.clone(),
        project_id: derive_project_id(id_source, inputs.owns.as_ref()),
    }))
}

/// The JSON result for a refused scope creation.
fn skipped_response(outcome: &AutoScopeOutcome) -> Value {
    match outcome {
        AutoScopeOutcome::SkippedDisabled => json!({ "skipped": "auto_scope_disabled" }),
        AutoScopeOutcome::SkippedUnsafeRoot => json!({ "skipped": "unsafe_auto_scope_root" }),
        AutoScopeOutcome::SkippedNotOwner => json!({ "skipped": "scope_dir_not_owned" }),
        AutoScopeOutcome::SkippedMarker => json!({ "skipped": "memd_skip_present" }),
        AutoScopeOutcome::Created | AutoScopeOutcome::AlreadyExists => {
            json!({ "skipped": "no_scope" })
        }
    }
}

/// True when the project has at least one visible fact or one experience case
/// row. A persistent store answers from its metadata counts, the ones the
/// `memory.md` digest uses; any other store answers from a listing.
async fn project_has_content<S: Store>(
    store: &S,
    tenant_id: &str,
    project_id: Option<&str>,
) -> Result<bool> {
    let tenant = TenantId::new(tenant_id)?;
    let Some(persistent) = store.as_persistent() else {
        let rows = store
            .list_chunks_for_project(&tenant, project_id, 1, 0)
            .await?;
        return Ok(!rows.is_empty());
    };
    let mut project_ids = Vec::new();
    if let Some(project) = project_id {
        project_ids.push(project.to_string());
        project_ids.extend(
            crate::ops::configured_project_aliases(&tenant, project)
                .into_iter()
                .filter(|alias| alias.origin_tenant_id == tenant.as_str())
                .filter_map(|alias| alias.origin_project_id),
        );
    }
    let scope = DigestScope {
        project_ids,
        include_unscoped: project_id.is_none(),
    };
    let counts = persistent.metadata().count_digest_rows(&tenant, &scope)?;
    Ok(counts.inside.visible + counts.inside.experience_projections > 0)
}

/// A scope that a first write publishes once the write has succeeded. Nothing
/// is on disk while it is pending, so a command that fails (bad input, a
/// rejected write, a store that will not open) leaves no scope behind, and a
/// project without a stored fact has no `.memd` directory.
pub struct PendingScope {
    plan: NewScope,
    scope_dir: PathBuf,
    project_dir: PathBuf,
    /// The owner rule of the plan; the publish checks its target with it.
    owns: Arc<Owns>,
}

impl std::fmt::Debug for PendingScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingScope")
            .field("plan", &self.plan)
            .field("scope_dir", &self.scope_dir)
            .field("project_dir", &self.project_dir)
            .finish_non_exhaustive()
    }
}

impl PendingScope {
    /// The directory that would hold `.memd/project_scope.json`.
    pub(super) fn scope_dir(&self) -> &Path {
        &self.scope_dir
    }

    /// Publish the scope file. Returns true when this call created it, false
    /// when a concurrent first write published one first (that file stays).
    /// Nothing is published, and the result is an error, when the target
    /// directory does not belong to the current user.
    pub fn publish(self) -> Result<bool> {
        let (outcome, _dir) = write_scope_with_fallback(
            &self.plan,
            &self.scope_dir,
            &self.project_dir,
            self.owns.as_ref(),
        )?;
        if outcome == AutoScopeOutcome::SkippedNotOwner {
            return Err(MemdError::ValidationError(format!(
                "no project scope published: {}",
                refusal_reason(&outcome)
            )));
        }
        Ok(outcome == AutoScopeOutcome::Created)
    }
}

/// Publish `plan` in `scope_dir`. A directory that cannot be written must not
/// fail the session: the scope then goes to `project_dir`, still named after
/// the repository. Both directories are checked for their owner right before
/// the write. Returns the outcome and the directory that holds the scope.
fn write_scope_with_fallback(
    plan: &NewScope,
    scope_dir: &Path,
    project_dir: &Path,
    owns: &Owns,
) -> Result<(AutoScopeOutcome, PathBuf)> {
    match plan.write(scope_dir, owns) {
        Err(MemdError::IoError(error)) if scope_dir != project_dir && is_unwritable(&error) => {
            Ok((plan.write(project_dir, owns)?, project_dir.to_path_buf()))
        }
        other => Ok((other?, scope_dir.to_path_buf())),
    }
}

/// A scope planned for a directory with none of its own.
pub(super) type PlannedScope = (ScopeIds, Option<PendingScope>);

/// Plan the scope of a directory that has none, the way session-start does,
/// without writing anything. Commands that start a project (the first write)
/// and commands that only read share this plan, so both use the same tenant
/// and project: the repository root or main checkout, else the directory
/// itself; the tenant from `MEMD_DEFAULT_TENANT`, then `USER`; the project from
/// the repository name.
///
/// The plan carries the tenant and project, and the pending scope to publish
/// after a write succeeded (`None` when a scope, including a legacy
/// `.memd/config.json`, already exists). A refusal (`Err`) is a `Skipped*`
/// outcome: auto-scope is off, a `.memd-skip` marker is present, the root is
/// unsafe (home or `/`), or another user owns the directory.
pub(super) fn plan_scope_for_first_write(
    start: &Path,
    inputs: &AutoScopeInputs,
) -> Result<std::result::Result<PlannedScope, AutoScopeOutcome>> {
    let project_dir = absolutize_project_dir(start)?;
    if project_dir.join(".memd-skip").exists() {
        return Ok(Err(AutoScopeOutcome::SkippedMarker));
    }
    let repository = locate_repository(&project_dir, inputs.home.as_deref(), inputs.owns.as_ref());
    if repository.as_ref().is_some_and(Repository::opted_out) {
        return Ok(Err(AutoScopeOutcome::SkippedMarker));
    }
    let (scope_dir, id_source) =
        match look_up_scope(&project_dir, repository.as_ref(), inputs.owns.as_ref()) {
            ScopeLookup::Found { ids, .. } => return Ok(Ok((ids, None))),
            ScopeLookup::Invalid { path, error } => {
                return Err(MemdError::ValidationError(format!(
                    "invalid scope file {}: {error}",
                    path.display()
                )))
            }
            ScopeLookup::Missing {
                scope_dir,
                id_source,
            } => (scope_dir, id_source),
        };
    let plan = match plan_new_scope(&scope_dir, &id_source, inputs)? {
        Ok(plan) => plan,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let ids = (plan.tenant_id.clone(), Some(plan.project_id.clone()));
    let pending = PendingScope {
        plan,
        scope_dir,
        project_dir,
        owns: Arc::clone(&inputs.owns),
    };
    Ok(Ok((ids, Some(pending))))
}

/// Why a scope cannot be planned, for an error message.
pub(super) fn refusal_reason(outcome: &AutoScopeOutcome) -> &'static str {
    match outcome {
        AutoScopeOutcome::SkippedDisabled => "automatic scope creation is off (MEMD_AUTO_SCOPE=0)",
        AutoScopeOutcome::SkippedMarker => "a .memd-skip marker opts this project out",
        AutoScopeOutcome::SkippedUnsafeRoot => {
            "the project root is the home directory or /, which never gets an automatic scope"
        }
        AutoScopeOutcome::SkippedNotOwner => "the directory belongs to another user",
        AutoScopeOutcome::Created | AutoScopeOutcome::AlreadyExists => "no scope is planned",
    }
}

/// Write `contents` to a temporary file in `dir`, then hard-link it to `name`.
/// The link fails if `name` exists, so the first publisher wins and no reader
/// sees a partial file. The temporary file is always removed.
///
/// A filesystem without hard links (FAT, some network mounts) rejects the
/// link. The temporary file is then renamed to `name` if `name` does not exist
/// yet. Two racers that both get that far write the same bytes, so the loser's
/// rename replaces the file with identical content. If `name` exists,
/// `AlreadyExists` is returned and the file is left alone. No path writes
/// `name` in place, so a reader never sees a partial file, and a crash leaves
/// at most a stray temporary file. The file and the directory are synced.
fn publish_new_file(dir: &Path, name: &str, contents: &[u8]) -> Result<AutoScopeOutcome> {
    publish_new_file_with(dir, name, contents, |from, to| std::fs::hard_link(from, to))
}

/// [`publish_new_file`] with the link step as a parameter, so tests can make
/// it fail the way a filesystem without hard links does.
fn publish_new_file_with(
    dir: &Path,
    name: &str,
    contents: &[u8],
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<AutoScopeOutcome> {
    static NEXT_TEMPORARY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temporary = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMPORARY.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let target = dir.join(name);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| file.write_all(contents).and_then(|()| file.sync_all()))
        .and_then(|()| match link(&temporary, &target) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                rename_unless_exists(dir, name, &temporary, &target)
            }
            linked => linked,
        })
        .and_then(|()| std::fs::File::open(dir).and_then(|directory| directory.sync_all()));
    let _ = std::fs::remove_file(&temporary);
    match written {
        Ok(()) => Ok(AutoScopeOutcome::Created),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(AutoScopeOutcome::AlreadyExists)
        }
        Err(error) => Err(error.into()),
    }
}

/// How long the rename fallback waits for another publisher's lock.
const PUBLISH_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Rename `temporary` to `target` unless `target` exists, with the existence
/// check and the rename under an exclusive lock file `.<name>.lock` in `dir`.
/// Another memd that publishes the same file without a hard link takes the same
/// lock, so it cannot slip a file in between our check and our rename. The
/// wait is bounded; a lock still held after it is an error that names the lock
/// file. A lock this call created is removed on every path.
///
/// Remaining window: a process that does not use this function (an editor,
/// `memd init`) can still write the file between the check and the rename. A
/// crash while holding the lock leaves the lock file; remove it by hand.
fn rename_unless_exists(
    dir: &Path,
    name: &str,
    temporary: &Path,
    target: &Path,
) -> std::io::Result<()> {
    struct Lock(PathBuf);
    impl Drop for Lock {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let lock_path = dir.join(format!(".{name}.lock"));
    let deadline = std::time::Instant::now() + PUBLISH_LOCK_WAIT;
    let _lock = loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => break Lock(lock_path.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "another process holds {}; remove it if no memd is running",
                            lock_path.display()
                        ),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => return Err(error),
        }
    };
    if target.symlink_metadata().is_ok() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(temporary, target)
}

/// The repository root that the facts' docs are checked against: the
/// checkout the session runs in (the worktree root for a linked worktree),
/// when the session directory lies below it. `None` at the root itself, and
/// outside any repository.
fn repo_dir_for(project_dir: &Path, repository: Option<&Repository>) -> Option<PathBuf> {
    repository
        .map(|repository| repository.repo_root.as_path())
        .filter(|root| *root != project_dir)
        .map(Path::to_path_buf)
}

/// True for the errors of a directory that session-start may not write.
fn is_unwritable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

/// The repository whose scope covers the session directory. A directory that
/// is itself a root is covered only by its main checkout, when it is a linked
/// worktree. A nested clone or a submodule is its own repository (`None`).
fn locate_repository(project_dir: &Path, home: Option<&Path>, owns: &Owns) -> Option<Repository> {
    enclosing_repository(project_dir, home, owns).filter(|repository| {
        repository.repo_root != project_dir || repository.main_checkout.is_some()
    })
}

/// Where the scope of a session directory is, or would be.
#[derive(Debug)]
enum ScopeLookup {
    /// A scope exists: the nearest one between the directory and the
    /// repository root, or the main checkout's.
    Found { scope_dir: PathBuf, ids: ScopeIds },
    /// No scope exists. One would go in `scope_dir` and be named after
    /// `id_source`.
    Missing {
        scope_dir: PathBuf,
        id_source: PathBuf,
    },
    /// A scope file exists but is invalid or unreadable.
    Invalid { path: PathBuf, error: MemdError },
}

/// Look up the scope of `project_dir`: its own scope first (project scope,
/// then legacy scope), then, inside a repository, the nearest one between its
/// parent and the repository root, then the main checkout's. The nearest valid
/// scope wins; an invalid one stops the walk. A scope that the current user
/// does not own is not read.
fn look_up_scope(project_dir: &Path, repository: Option<&Repository>, owns: &Owns) -> ScopeLookup {
    let directories = std::iter::once(project_dir).chain(repository.into_iter().flat_map(|r| {
        project_dir
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(&r.repo_root))
            .chain(r.main_checkout.as_deref())
    }));
    for dir in directories {
        match read_scope_at(dir, owns) {
            Ok(Some(ids)) => {
                return ScopeLookup::Found {
                    scope_dir: dir.to_path_buf(),
                    ids,
                }
            }
            Ok(None) => {}
            Err(invalid) => {
                let (path, error) = *invalid;
                return ScopeLookup::Invalid { path, error };
            }
        }
    }
    let root = repository.map_or(project_dir, Repository::root);
    ScopeLookup::Missing {
        scope_dir: root.to_path_buf(),
        id_source: root.to_path_buf(),
    }
}

/// Derive a `project_id` from the repo basename via `sanitize_id`.
/// A linked git worktree uses the basename of its main checkout, so every
/// worktree of one repo shares one project, when the current user owns that
/// main checkout. Pathological inputs (`/`, `.`, missing basename) fall back to
/// `"project"`.
fn derive_project_id(project_dir: &Path, owns: &Owns) -> String {
    let main_checkout = trusted_main_checkout(project_dir, owns);
    let raw = main_checkout
        .as_deref()
        .unwrap_or(project_dir)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    sanitize_id(raw, "project")
}

/// Sanitise a raw string into an id safe for `TenantId::validate`
/// (ASCII alphanumeric + `_`, lowercased) and bounded by
/// `MAX_AUTO_ID_LEN` so the resulting directory names stay sane.
///
/// Non-ASCII characters are dropped (replaced with a single `_` run).
/// This is lossy for repo names like `café`, which becomes `caf`. We
/// accept the loss in v1 — anyone with a non-ASCII repo name can
/// override with `MEMD_DEFAULT_TENANT` / `memd init`.
fn sanitize_id(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_AUTO_ID_LEN));
    let mut last_underscore = false;
    for ch in raw.chars() {
        if out.len() >= MAX_AUTO_ID_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_underscore = false;
        } else if !last_underscore && !out.is_empty() {
            // Skip leading separators (out empty) and collapse runs.
            out.push('_');
            last_underscore = true;
        }
    }
    let trimmed = out.trim_end_matches('_').to_string();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::scope::main_checkout_of_linked_worktree;
    use crate::cli::scope::tests::owned_below;
    use crate::experience::{record_case, CaseFile, ExperienceContext};
    use crate::hit_stats::{record_hits_to_data_dir, HitRecord};
    use crate::store::{MemoryStore, PersistentStore, PersistentStoreConfig};
    use crate::types::{ChunkType, MemoryChunk};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn disabled_inputs() -> AutoScopeInputs {
        AutoScopeInputs {
            default_tenant: "ignored".to_string(),
            enabled: false,
            consolidate: false,
            owns: Arc::new(owned_by_current_user),
            home: canonical_home(),
        }
    }

    fn enabled_inputs(tenant: &str) -> AutoScopeInputs {
        AutoScopeInputs {
            default_tenant: tenant.to_string(),
            enabled: true,
            consolidate: false,
            owns: Arc::new(owned_by_current_user),
            home: canonical_home(),
        }
    }

    fn inputs_owning_nothing() -> AutoScopeInputs {
        AutoScopeInputs {
            owns: Arc::new(|_| false),
            ..enabled_inputs("alice")
        }
    }

    fn write_scope(dir: &Path, tenant: &str, project: &str) {
        std::fs::create_dir_all(dir.join(".memd")).unwrap();
        let scope = ProjectScopeConfig {
            tenant_id: tenant.to_string(),
            project_id: Some(project.to_string()),
            interface: "cli".to_string(),
            cli_command: "memd".to_string(),
            agent_context_output: ".memd/context.md".to_string(),
            project_dir: dir.display().to_string(),
        };
        std::fs::write(
            dir.join(".memd/project_scope.json"),
            format!("{}\n", serde_json::to_string_pretty(&scope).unwrap()),
        )
        .unwrap();
    }

    fn read_scope_json(dir: &Path) -> Value {
        serde_json::from_str(
            &std::fs::read_to_string(dir.join(".memd/project_scope.json")).unwrap(),
        )
        .unwrap()
    }

    fn entries(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    fn linked_worktree_layout(root: &Path, relative_gitdir: bool) -> (PathBuf, PathBuf) {
        let main = root.join("My-Repo");
        let admin = main.join(".git/worktrees/cc-wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let worktree = main.join(".claude/worktrees/cc-20261017-074438-555a");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}/.git\n", worktree.display()),
        )
        .unwrap();
        let target = if relative_gitdir {
            "../../../.git/worktrees/cc-wt".to_string()
        } else {
            admin.display().to_string()
        };
        std::fs::write(worktree.join(".git"), format!("gitdir: {target}\n")).unwrap();
        (main, worktree)
    }

    fn linked_worktree_at(root: &Path, inside_main: bool) -> (PathBuf, PathBuf) {
        if inside_main {
            return linked_worktree_layout(root, false);
        }
        let main = root.join("Main-Repo");
        let admin = main.join(".git/worktrees/sibling-wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let worktree = root.join("sibling-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}/.git\n", worktree.display()),
        )
        .unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        (main, worktree)
    }

    fn repository_with_a_symlinked_memd(root: &Path) -> (PathBuf, PathBuf) {
        let repo = root.join("repo");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, repo.join(".memd")).unwrap();
        (repo, elsewhere)
    }

    fn repository_with_subdirectory(root: &Path) -> (PathBuf, PathBuf) {
        let repo = root.join("Fresh-Repo");
        let sub = repo.join("review");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        (repo, sub)
    }

    fn home_with_a_scope_and_a_loose_folder(root: &Path) -> (PathBuf, PathBuf) {
        let home = root.join("home");
        let folder = home.join("Downloads/My-Folder");
        std::fs::create_dir_all(&folder).unwrap();
        write_scope(&home, "home_tenant", "home_project");
        (home, folder)
    }

    fn open_test_store(data_dir: &Path) -> PersistentStore {
        PersistentStore::open(PersistentStoreConfig {
            data_dir: data_dir.to_path_buf(),
            enable_dense_search: false,
            enable_hybrid_search: false,
            backfill_hnsw_on_startup: false,
            ..Default::default()
        })
        .unwrap()
    }

    fn ids_a_start_would_use(dir: &Path) -> Option<ScopeIds> {
        let dir = absolutize_project_dir(dir).unwrap();
        let repository =
            locate_repository(&dir, canonical_home().as_deref(), &owned_by_current_user);
        match look_up_scope(&dir, repository.as_ref(), &owned_by_current_user) {
            ScopeLookup::Found { ids, .. } => Some(ids),
            ScopeLookup::Missing { id_source, .. } => Some((
                "alice".to_string(),
                Some(derive_project_id(&id_source, &owned_by_current_user)),
            )),
            ScopeLookup::Invalid { .. } => None,
        }
    }

    async fn seed_content<S: Store>(store: &S, dir: &Path) {
        let Some((tenant, project)) = ids_a_start_would_use(dir) else {
            return;
        };
        let mut chunk = MemoryChunk::new(
            TenantId::new(&tenant).unwrap(),
            "Seeded fact: this project has stored content.",
            ChunkType::Summary,
        );
        if let Some(project) = project {
            chunk = chunk.with_project(ProjectId::from(project.as_str()));
        }
        store.add(chunk).await.unwrap();
    }

    async fn seed_fact(store: &PersistentStore, tenant: &str, project: &str) {
        let chunk = MemoryChunk::new(
            TenantId::new(tenant).unwrap(),
            "Seeded fact: this project has stored content.",
            ChunkType::Summary,
        )
        .with_project(ProjectId::from(project));
        store.add(chunk).await.unwrap();
    }

    async fn add_unconsolidated_chunks(store: &PersistentStore, project: &str, count: usize) {
        for index in 0..count {
            store
                .add(
                    MemoryChunk::new(
                        TenantId::new("alice").unwrap(),
                        format!(
                            "Observation {index}: the {project} project uses fact number {index}."
                        ),
                        ChunkType::Summary,
                    )
                    .with_project(ProjectId::from(project)),
                )
                .await
                .unwrap();
        }
    }

    async fn start_in(store: &PersistentStore, project_dir: &Path) -> Value {
        run_session_start_inner(
            store,
            SessionStartOptions {
                project_dir: project_dir.to_path_buf(),
            },
            enabled_inputs("alice"),
        )
        .await
        .unwrap()
    }

    async fn start(project_dir: &Path) -> Value {
        let data = tempdir().unwrap();
        let store = open_test_store(data.path());
        seed_content(&store, project_dir).await;
        start_in(&store, project_dir).await
    }

    async fn start_empty(project_dir: &Path) -> Value {
        let data = tempdir().unwrap();
        let store = open_test_store(data.path());
        start_in(&store, project_dir).await
    }

    async fn start_below(store: &PersistentStore, project_dir: &Path, home: &Path) -> Value {
        run_session_start_inner(
            store,
            SessionStartOptions {
                project_dir: project_dir.to_path_buf(),
            },
            AutoScopeInputs {
                home: Some(home.to_path_buf()),
                ..enabled_inputs("alice")
            },
        )
        .await
        .unwrap()
    }

    #[test]
    fn native_hook_payload_allowlist_and_size_limit() {
        let dir = tempdir().unwrap();
        let payload = json!({
            "session_id": "claude-session",
            "thread_id": "claude-thread",
            "agent_id": "worker-2",
            "parent_agent_id": "lead-1",
            "model": "claude-fable-5",
            "cwd": dir.path(),
            "prompt": "do not retain this prompt",
            "transcript_path": "/private/native-transcript.jsonl",
            "tool_input": {"secret": "do not retain this tool input"}
        });

        let context = parse_native_hook_context(
            NativeHookHarness::Claude,
            std::io::Cursor::new(serde_json::to_vec(&payload).unwrap()),
            Path::new("/unused"),
        )
        .unwrap();
        let serialized = serde_json::to_string(&context).unwrap();

        assert_eq!(context.harness.as_deref(), Some("claude"));
        assert_eq!(context.native_session_id.as_deref(), Some("claude-session"));
        assert_eq!(context.native_thread_id.as_deref(), Some("claude-thread"));
        assert_eq!(context.native_agent_id.as_deref(), Some("worker-2"));
        assert_eq!(context.native_parent_id.as_deref(), Some("lead-1"));
        assert_eq!(context.model.as_deref(), Some("claude-fable-5"));
        assert_eq!(context.cwd.as_deref(), dir.path().to_str());
        assert_eq!(
            native_hook_project_dir(Path::new("."), &context),
            dir.path()
        );
        assert_eq!(
            native_hook_project_dir(Path::new("/explicit/project"), &context),
            Path::new("/explicit/project")
        );
        for forbidden in ["prompt", "transcript", "tool_input", "do not retain"] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }

        // Oversized payloads are rejected.
        let oversized = vec![b' '; MAX_NATIVE_HOOK_BYTES as usize + 1];
        let error = parse_native_hook_context(
            NativeHookHarness::Codex,
            std::io::Cursor::new(oversized),
            Path::new("."),
        )
        .unwrap_err();
        assert!(error.to_string().contains("exceeds 65536 bytes"));
    }

    #[tokio::test]
    async fn auto_scope_disabled_minimal_creation_and_existing_preservation() {
        // 1. Disabled auto-scope is a clean noop.
        let store = MemoryStore::new();
        let disabled_dir = tempdir().unwrap();
        let disabled = run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: disabled_dir.path().to_path_buf(),
            },
            disabled_inputs(),
        )
        .await
        .unwrap();
        assert_eq!(disabled["skipped"], "auto_scope_disabled");
        assert!(!disabled_dir
            .path()
            .join(".memd/project_scope.json")
            .exists());

        // 2. Enabled auto-scope writes only minimal project_scope.json + memory.md.
        let auto_root = tempdir().unwrap();
        let project_dir = auto_root.path().join("my-cool-repo");
        std::fs::create_dir_all(&project_dir).unwrap();
        seed_content(&store, &project_dir).await;
        let created = run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: project_dir.clone(),
            },
            enabled_inputs("alice"),
        )
        .await
        .unwrap();
        assert_eq!(created["auto_scoped"], true);
        assert!(created.get("memory_md").is_some());
        let scope = read_scope_json(&project_dir);
        assert_eq!(scope["tenant_id"], "alice");
        assert_eq!(scope["project_id"], "my_cool_repo");
        assert_eq!(scope["interface"], "cli");
        assert!(!project_dir.join("AGENTS.md").exists());
        assert!(!project_dir.join("CLAUDE.md").exists());
        assert!(!project_dir.join(".memd/tenant_scope.json").exists());
        assert!(!project_dir.join(".memd/memory_guardrails.md").exists());
        assert!(project_dir.join("memory.md").exists());

        // 3. Existing scope is left untouched.
        let existing_dir = tempdir().unwrap();
        write_scope(existing_dir.path(), "preexisting", "keep_me");
        let before =
            std::fs::read_to_string(existing_dir.path().join(".memd/project_scope.json")).unwrap();
        seed_content(&store, existing_dir.path()).await;
        let kept = run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: existing_dir.path().to_path_buf(),
            },
            enabled_inputs("would_overwrite"),
        )
        .await
        .unwrap();
        assert_eq!(kept["auto_scoped"], false);
        let after =
            std::fs::read_to_string(existing_dir.path().join(".memd/project_scope.json")).unwrap();
        assert_eq!(
            before, after,
            "auto-scope must not overwrite existing scope"
        );
    }

    #[tokio::test]
    async fn memd_skip_marker_suppresses_auto_init_subdirs_and_worktrees() {
        let store = MemoryStore::new();

        // 1. Unscoped dir with .memd-skip
        let d1 = tempdir().unwrap();
        std::fs::write(d1.path().join(".memd-skip"), "").unwrap();
        let r1 = run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: d1.path().to_path_buf(),
            },
            enabled_inputs("alice"),
        )
        .await
        .unwrap();
        assert_eq!(r1["skipped"], "memd_skip_present");
        assert!(!d1.path().join(".memd/project_scope.json").exists());

        // 2. Initialized dir with .memd-skip preserves scope and memory.md
        let d2 = tempdir().unwrap();
        write_scope(d2.path(), "preexisting", "keep_me");
        let scope_bytes = std::fs::read(d2.path().join(".memd/project_scope.json")).unwrap();
        std::fs::write(d2.path().join("memory.md"), "keep existing memory\n").unwrap();
        std::fs::write(d2.path().join(".memd-skip"), "").unwrap();
        let r2 = run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: d2.path().to_path_buf(),
            },
            enabled_inputs("ignored"),
        )
        .await
        .unwrap();
        assert_eq!(r2["skipped"], "memd_skip_present");
        assert_eq!(
            std::fs::read(d2.path().join(".memd/project_scope.json")).unwrap(),
            scope_bytes
        );
        assert_eq!(
            std::fs::read_to_string(d2.path().join("memory.md")).unwrap(),
            "keep existing memory\n"
        );

        // 3. Repo root .memd-skip suppresses unscoped subdir, scoped repo subdir, and subdir scope
        for case in ["unscoped_repo", "scoped_repo", "scoped_subdir"] {
            let tmp = tempdir().unwrap();
            let root = tmp.path().join("repo-root");
            std::fs::create_dir_all(root.join(".git")).unwrap();
            std::fs::write(root.join(".memd-skip"), "").unwrap();
            let sub = root.join("sub");
            std::fs::create_dir_all(&sub).unwrap();
            match case {
                "scoped_repo" => write_scope(&root, "alice", "repo"),
                "scoped_subdir" => write_scope(&sub, "alice", "sub_project"),
                _ => {}
            }
            let r = start(&sub).await;
            assert_eq!(r["skipped"], "memd_skip_present", "case {case}");
            assert!(!sub.join("memory.md").exists(), "case {case}");
            if case == "unscoped_repo" {
                assert!(!root.join(".memd").exists());
                assert!(!sub.join(".memd").exists());
            }
        }

        // 4. Main checkout .memd-skip opts out linked worktrees
        let wt_tmp = tempdir().unwrap();
        let (main, worktree) = linked_worktree_at(wt_tmp.path(), false);
        write_scope(&main, "alice", "repo");
        std::fs::write(main.join(".memd-skip"), "").unwrap();
        let r_wt = start(&worktree).await;
        assert_eq!(r_wt["skipped"], "memd_skip_present");
        assert!(!worktree.join("memory.md").exists());
        assert!(!worktree.join(".memd").exists());
    }

    #[test]
    fn derive_project_id_sanitize_and_from_env_cases() {
        for (path, expected) in [
            ("/tmp/Foo-Bar.v2", "foo_bar_v2"),
            ("/tmp/__weird__", "weird"),
            ("/", "project"),
            (".", "project"),
            ("/tmp/café", "caf"),
        ] {
            assert_eq!(
                derive_project_id(Path::new(path), &owned_by_current_user),
                expected,
                "path={path}"
            );
        }

        // Linked worktrees (absolute and relative gitdir) derive from main checkout.
        for relative in [false, true] {
            let tmp = tempdir().unwrap();
            let (main, worktree) = linked_worktree_layout(tmp.path(), relative);
            assert_eq!(derive_project_id(&main, &owned_by_current_user), "my_repo");
            assert_eq!(
                derive_project_id(&worktree, &owned_by_current_user),
                "my_repo",
                "relative={relative}"
            );
        }

        // Plain repo, non-git dir, submodule (no commondir), and broken `.git` keep basename.
        let tmp = tempdir().unwrap();
        let plain = tmp.path().join("Plain-Repo");
        std::fs::create_dir_all(plain.join(".git")).unwrap();
        assert_eq!(
            derive_project_id(&plain, &owned_by_current_user),
            "plain_repo"
        );

        let non_git = tmp.path().join("scratch");
        std::fs::create_dir_all(&non_git).unwrap();
        assert_eq!(
            derive_project_id(&non_git, &owned_by_current_user),
            "scratch"
        );

        let super_repo = tmp.path().join("super");
        let module_git = super_repo.join(".git/modules/sub");
        std::fs::create_dir_all(&module_git).unwrap();
        let submodule = super_repo.join("Sub-Module");
        std::fs::create_dir_all(&submodule).unwrap();
        std::fs::write(
            submodule.join(".git"),
            format!("gitdir: {}\n", module_git.display()),
        )
        .unwrap();
        assert_eq!(
            derive_project_id(&submodule, &owned_by_current_user),
            "sub_module"
        );

        let broken = tmp.path().join("Broken-Tree");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(".git"), "gitdir: /does/not/exist\n").unwrap();
        assert_eq!(
            derive_project_id(&broken, &owned_by_current_user),
            "broken_tree"
        );

        // sanitize_id caps length, satisfies TenantId rules, collapses separators.
        let out = sanitize_id(&"a".repeat(500), "fallback");
        assert!(out.len() <= MAX_AUTO_ID_LEN);
        assert!(TenantId::validate(&out).is_ok());
        assert_eq!(sanitize_id("Felix-Schulz", "x"), "felix_schulz");
        assert_eq!(sanitize_id("   ", "fallback"), "fallback");

        // from_env produces a non-empty valid tenant id.
        let env_inputs = AutoScopeInputs::from_env();
        assert!(!env_inputs.default_tenant.is_empty());
        assert!(TenantId::validate(&env_inputs.default_tenant).is_ok());
    }

    #[tokio::test]
    async fn legacy_and_invalid_scope_handling() {
        let store = MemoryStore::new();

        // Invalid project_scope.json, invalid legacy config.json, and legacy missing tenant_id
        for (name, rel_file, body, diag_needle) in [
            (
                "recover-me",
                ".memd/project_scope.json",
                b"{not json".as_slice(),
                "was preserved",
            ),
            (
                "legacy-bad",
                ".memd/config.json",
                b"{not legacy json".as_slice(),
                "was preserved",
            ),
            (
                "legacy-no-tenant",
                ".memd/config.json",
                b"{\"project_id\":\"must_not_be_replaced\"}\n".as_slice(),
                "missing tenant_id",
            ),
        ] {
            let dir = tempdir().unwrap();
            let project_dir = dir.path().join(name);
            std::fs::create_dir_all(project_dir.join(".memd")).unwrap();
            let file_path = project_dir.join(rel_file);
            std::fs::write(&file_path, body).unwrap();

            let result = run_session_start_inner(
                &store,
                SessionStartOptions {
                    project_dir: project_dir.clone(),
                },
                enabled_inputs("would_mask_routing"),
            )
            .await
            .unwrap();
            assert_eq!(result["skipped"], "invalid_project_scope", "case {name}");
            assert_eq!(result["project_scope"], file_path.display().to_string());
            assert!(
                result["diagnostic"].as_str().unwrap().contains(diag_needle),
                "case {name}: {result}"
            );
            assert_eq!(std::fs::read(&file_path).unwrap(), body);
            if rel_file.ends_with("config.json") {
                assert!(!project_dir.join(".memd/project_scope.json").exists());
            }
            assert!(!project_dir.join("memory.md").exists());
        }

        // Legacy config.json without scope keys (e.g. wiki-only) is preserved while auto-scoping.
        let wiki_tmp = tempdir().unwrap();
        let wiki_dir = wiki_tmp.path().join("wiki-repo");
        std::fs::create_dir_all(wiki_dir.join(".memd")).unwrap();
        let wiki_cfg = wiki_dir.join(".memd/config.json");
        let wiki_body = b"{\n  \"wiki\": {\"outdir\": \"wiki\"}\n}\n";
        std::fs::write(&wiki_cfg, wiki_body).unwrap();
        seed_content(&store, &wiki_dir).await;
        let wiki_res = run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: wiki_dir.clone(),
            },
            enabled_inputs("alice"),
        )
        .await
        .unwrap();
        assert_eq!(wiki_res["auto_scoped"], true);
        assert_eq!(std::fs::read(&wiki_cfg).unwrap(), wiki_body);
        assert_eq!(read_scope_json(&wiki_dir)["tenant_id"], "alice");
        assert_eq!(read_scope_json(&wiki_dir)["project_id"], "wiki_repo");
        assert!(wiki_dir.join("memory.md").exists());

        // Valid legacy scope is preserved as fallback without writing project_scope.json.
        let leg_tmp = tempdir().unwrap();
        let leg_dir = leg_tmp.path().join("legacy-repo");
        std::fs::create_dir_all(leg_dir.join(".memd")).unwrap();
        let leg_cfg = leg_dir.join(".memd/config.json");
        let leg_body = b"{\n  \"tenant_id\": \"legacy_tenant\",\n  \"project_id\": \"legacy_project\",\n  \"wiki\": {\"outdir\": \"wiki\"}\n}\n";
        std::fs::write(&leg_cfg, leg_body).unwrap();
        seed_content(&store, &leg_dir).await;
        let leg_res = run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: leg_dir.clone(),
            },
            enabled_inputs("would_replace_legacy"),
        )
        .await
        .unwrap();
        assert_eq!(leg_res["auto_scoped"], false);
        assert_eq!(leg_res["memory_md"]["tenant_id"], "legacy_tenant");
        assert_eq!(leg_res["memory_md"]["project_id"], "legacy_project");
        assert_eq!(std::fs::read(&leg_cfg).unwrap(), leg_body);
        assert!(!leg_dir.join(".memd/project_scope.json").exists());
        assert!(leg_dir.join("memory.md").exists());
    }

    #[tokio::test]
    async fn legacy_and_invalid_scope_on_subdirectory_walk() {
        // 1. Valid legacy scope at repo root inherited from subdir without shadowing scope.
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("repo-root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".memd")).unwrap();
        std::fs::write(
            root.join(".memd/config.json"),
            b"{\"tenant_id\":\"legacy_tenant\",\"project_id\":\"legacy_project\"}\n",
        )
        .unwrap();
        let review = root.join("review");
        std::fs::create_dir_all(&review).unwrap();
        let ok = start(&review).await;
        assert_eq!(ok["auto_scoped"], false);
        assert_eq!(ok["scope_dir"], root.display().to_string());
        assert_eq!(ok["memory_md"]["tenant_id"], "legacy_tenant");
        assert_eq!(ok["memory_md"]["project_id"], "legacy_project");
        assert!(!root.join(".memd/project_scope.json").exists());
        assert!(!review.join(".memd").exists());

        // 2. Invalid project_scope.json or config.json at repo root stops subdir start.
        for (rel_file, body) in [
            (".memd/project_scope.json", b"{not json".as_slice()),
            (".memd/config.json", b"{not legacy json".as_slice()),
        ] {
            let bad_tmp = tempdir().unwrap();
            let bad_root = bad_tmp.path().join("repo-root");
            std::fs::create_dir_all(bad_root.join(".git")).unwrap();
            std::fs::create_dir_all(bad_root.join(".memd")).unwrap();
            let scope_path = bad_root.join(rel_file);
            std::fs::write(&scope_path, body).unwrap();
            let sub = bad_root.join("review");
            std::fs::create_dir_all(&sub).unwrap();

            let res = start(&sub).await;
            assert_eq!(res["skipped"], "invalid_project_scope");
            assert_eq!(res["project_scope"], scope_path.display().to_string());
            assert_eq!(std::fs::read(&scope_path).unwrap(), body);
            if rel_file.ends_with("config.json") {
                assert!(!bad_root.join(".memd/project_scope.json").exists());
            }
            assert!(!sub.join(".memd").exists());
            assert!(!sub.join("memory.md").exists());
        }
    }

    #[test]
    fn auto_scope_atomic_publish_and_non_truncation() {
        // Creating a fresh scope leaves no temporary files.
        let dir = tempdir().unwrap();
        let outcome =
            maybe_auto_create_scope(dir.path(), dir.path(), &enabled_inputs("alice")).unwrap();
        assert_eq!(outcome, AutoScopeOutcome::Created);
        assert_eq!(entries(&dir.path().join(".memd")), ["project_scope.json"]);
        assert_eq!(read_scope_json(dir.path())["tenant_id"], "alice");

        // Concurrent/existing scope is never truncated or replaced.
        let existing = tempdir().unwrap();
        std::fs::create_dir_all(existing.path().join(".memd")).unwrap();
        let scope_path = existing.path().join(".memd/project_scope.json");
        let original = b"created by a concurrent startup\n";
        std::fs::write(&scope_path, original).unwrap();
        let second =
            maybe_auto_create_scope(existing.path(), existing.path(), &enabled_inputs("alice"))
                .unwrap();
        assert_eq!(second, AutoScopeOutcome::AlreadyExists);
        assert_eq!(std::fs::read(scope_path).unwrap(), original);
        assert_eq!(
            entries(&existing.path().join(".memd")),
            ["project_scope.json"]
        );
    }

    #[test]
    fn publish_rename_fallback_creates_and_never_replaces_existing() {
        let dir = tempdir().unwrap();
        let unsupported_checked = |from: &Path, to: &Path| {
            assert!(!to.exists(), "target visible before publish");
            assert_eq!(std::fs::read(from).unwrap(), b"complete contents\n");
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "no hard links",
            ))
        };
        let created = publish_new_file_with(
            dir.path(),
            "scope.json",
            b"complete contents\n",
            unsupported_checked,
        )
        .unwrap();
        assert_eq!(created, AutoScopeOutcome::Created);
        assert_eq!(
            std::fs::read(dir.path().join("scope.json")).unwrap(),
            b"complete contents\n"
        );
        assert_eq!(entries(dir.path()), ["scope.json"]);

        // Second publisher never replaces the existing file.
        let unsupported = |_: &Path, _: &Path| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "no hard links",
            ))
        };
        let second =
            publish_new_file_with(dir.path(), "scope.json", b"second publisher\n", unsupported)
                .unwrap();
        assert_eq!(second, AutoScopeOutcome::AlreadyExists);
        assert_eq!(
            std::fs::read(dir.path().join("scope.json")).unwrap(),
            b"complete contents\n"
        );
        assert_eq!(entries(dir.path()), ["scope.json"]);
    }

    #[test]
    fn publish_rename_fallback_lock_contention_and_timeout() {
        let unsupported = |_: &Path, _: &Path| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "no hard links",
            ))
        };

        // 1. Concurrent lock holder publishes first and releases; waiter sees AlreadyExists.
        let dir = tempdir().unwrap();
        let lock = dir.path().join(".scope.json.lock");
        std::fs::write(&lock, b"").unwrap();
        let other = std::thread::spawn({
            let dir = dir.path().to_path_buf();
            let lock = lock.clone();
            move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                std::fs::write(dir.join("scope.json"), b"other tenant\n").unwrap();
                std::fs::remove_file(lock).unwrap();
            }
        });
        let outcome =
            publish_new_file_with(dir.path(), "scope.json", b"our tenant\n", unsupported).unwrap();
        other.join().unwrap();
        assert_eq!(outcome, AutoScopeOutcome::AlreadyExists);
        assert_eq!(
            std::fs::read(dir.path().join("scope.json")).unwrap(),
            b"other tenant\n"
        );
        assert_eq!(entries(dir.path()), ["scope.json"]);

        // 2. Never-released lock times out cleanly and leaves the foreign lock file intact.
        let stuck = tempdir().unwrap();
        std::fs::write(stuck.path().join(".scope.json.lock"), b"").unwrap();
        let started = std::time::Instant::now();
        let error =
            publish_new_file_with(stuck.path(), "scope.json", b"x\n", unsupported).unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(error.to_string().contains(".scope.json.lock"), "{error}");
        assert!(!stuck.path().join("scope.json").exists());
        assert!(stuck.path().join(".scope.json.lock").exists());
    }

    #[tokio::test]
    async fn foreign_owner_refusal_planning_writing_and_session_start() {
        assert_eq!(
            skipped_response(&AutoScopeOutcome::SkippedNotOwner),
            json!({ "skipped": "scope_dir_not_owned" })
        );
        assert_eq!(
            refusal_reason(&AutoScopeOutcome::SkippedNotOwner),
            "the directory belongs to another user"
        );

        let dir = tempdir().unwrap();
        let refused = plan_new_scope(dir.path(), dir.path(), &inputs_owning_nothing()).unwrap();
        assert_eq!(refused.unwrap_err(), AutoScopeOutcome::SkippedNotOwner);
        assert_eq!(
            maybe_auto_create_scope(dir.path(), dir.path(), &inputs_owning_nothing()).unwrap(),
            AutoScopeOutcome::SkippedNotOwner
        );
        assert!(!dir.path().join(".memd").exists());
        assert!(
            plan_new_scope(dir.path(), dir.path(), &enabled_inputs("alice"))
                .unwrap()
                .is_ok()
        );

        // Direct NewScope::write into unowned dir writes nothing.
        let plan = NewScope {
            tenant_id: "alice".to_string(),
            project_id: "project".to_string(),
        };
        assert_eq!(
            plan.write(dir.path(), &|_: &Path| false).unwrap(),
            AutoScopeOutcome::SkippedNotOwner
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        // session_start in unowned dir skips and creates neither .memd nor memory.md.
        let store = MemoryStore::new();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let result = run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: project.clone(),
            },
            inputs_owning_nothing(),
        )
        .await
        .unwrap();
        assert_eq!(result["skipped"], "scope_dir_not_owned");
        assert!(!project.join(".memd").exists());
        assert!(!project.join("memory.md").exists());
    }

    #[test]
    fn foreign_owner_scope_file_not_read_or_adopted() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let project = root.join("project");
        write_scope(&project, "intruder", "stolen");
        let scope_file = project.join(".memd/project_scope.json");
        let legacy_file = project.join(".memd/config.json");
        std::fs::write(&legacy_file, r#"{"tenant_id":"legacy","project_id":"old"}"#).unwrap();

        // Owned: project_scope wins for read and first-write planning.
        assert_eq!(
            read_scope_at(&project, &owned_by_current_user)
                .unwrap()
                .unwrap()
                .0,
            "intruder"
        );
        let ((tenant, _), pending) = plan_scope_for_first_write(&project, &enabled_inputs("alice"))
            .unwrap()
            .unwrap();
        assert_eq!(tenant, "intruder");
        assert!(pending.is_none());

        // Foreign project_scope falls back to legacy; both foreign -> None.
        let owns = owned_below(&root, &[&scope_file]);
        assert_eq!(read_scope_at(&project, &owns).unwrap().unwrap().0, "legacy");
        let owns_neither = owned_below(&root, &[&scope_file, &legacy_file]);
        assert!(read_scope_at(&project, &owns_neither).unwrap().is_none());

        // First write does not adopt foreign scope file.
        std::fs::remove_file(&legacy_file).unwrap();
        let inputs = AutoScopeInputs {
            owns: Arc::new(owned_below(&root, &[&scope_file])),
            ..enabled_inputs("alice")
        };
        let ((tenant, project_id), pending) = plan_scope_for_first_write(&project, &inputs)
            .unwrap()
            .unwrap();
        assert_eq!(tenant, "alice");
        assert_eq!(project_id.as_deref(), Some("project"));
        assert_eq!(pending.unwrap().scope_dir(), project);

        // Foreign unreadable `.memd` directory returns None without failing.
        let memd = project.join(".memd");
        std::fs::set_permissions(&memd, std::fs::Permissions::from_mode(0o000)).unwrap();
        let foreign_memd = read_scope_at(&project, &owned_below(&root, &[&memd]));
        std::fs::set_permissions(&memd, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(foreign_memd.unwrap().is_none());
    }

    #[tokio::test]
    async fn symlinked_memd_directory_blocked_for_publish_and_session_start() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (repo, elsewhere) = repository_with_a_symlinked_memd(&root);

        // PendingScope::publish refuses to write through symlinked `.memd`.
        let (_, pending) = plan_scope_for_first_write(&repo, &enabled_inputs("alice"))
            .unwrap()
            .unwrap();
        let error = pending.unwrap().publish().unwrap_err();
        assert!(
            error.to_string().contains("belongs to another user"),
            "{error}"
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);

        // session_start skips with scope_dir_not_owned and leaves elsewhere empty.
        let result = start(&repo).await;
        assert_eq!(result["skipped"], "scope_dir_not_owned");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(!repo.join("memory.md").exists());
    }

    #[tokio::test]
    async fn publish_fallback_checks_ownership_and_handles_unwritable_root() {
        // 1. Fallback directory owned by another user is refused.
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("repo");
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let inputs = AutoScopeInputs {
            owns: Arc::new(owned_below(&root, &[&sub])),
            ..enabled_inputs("alice")
        };
        let (_, pending) = plan_scope_for_first_write(&sub, &inputs).unwrap().unwrap();
        let pending = pending.unwrap();
        assert_eq!(pending.scope_dir(), repo);

        std::fs::set_permissions(&repo, std::fs::Permissions::from_mode(0o555)).unwrap();
        let published = pending.publish();
        std::fs::set_permissions(&repo, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!sub.join(".memd").exists());
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            assert!(published.is_err());
        }

        // 2. Unwritable owned repo root falls back to owned session subdirectory.
        let tmp = tempdir().unwrap();
        let locked_root = tmp.path().join("Locked-Repo");
        std::fs::create_dir_all(locked_root.join(".git")).unwrap();
        let review = locked_root.join("review");
        std::fs::create_dir_all(&review).unwrap();
        std::fs::set_permissions(&locked_root, std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable_anyway = std::fs::create_dir(locked_root.join("probe")).is_ok();

        let result = start(&review).await;
        std::fs::set_permissions(&locked_root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !writable_anyway {
            assert_eq!(result["auto_scoped"], true);
            assert!(result.get("scope_dir").is_none());
            assert_eq!(read_scope_json(&review)["project_id"], "locked_repo");
            assert!(!locked_root.join(".memd").exists());
            assert!(review.join("memory.md").exists());
        }
    }

    #[tokio::test]
    async fn unsafe_scope_root_and_home_repo_boundary() {
        let home = Path::new("/home/someone");
        assert!(is_unsafe_scope_root(Path::new("/"), Some(home)));
        assert!(is_unsafe_scope_root(home, Some(home)));
        assert!(!is_unsafe_scope_root(
            Path::new("/home/someone/repo"),
            Some(home)
        ));
        assert!(!is_unsafe_scope_root(Path::new("/srv/repo"), None));

        // A repository at home is ignored for subdirectories when home is passed.
        let tmp = tempdir().unwrap();
        let fake_home = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(fake_home.join(".git")).unwrap();
        write_scope(&fake_home, "alice", "home");
        let sub = fake_home.join("notes");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(locate_repository(&sub, Some(&fake_home), &owned_by_current_user).is_none());
        let repo = locate_repository(&sub, None, &owned_by_current_user).unwrap();
        assert!(matches!(
            look_up_scope(&sub, Some(&repo), &owned_by_current_user),
            ScopeLookup::Found { .. }
        ));

        // A directory outside any repository gets its own scope without touching parents.
        let outside = tempdir().unwrap();
        let project_dir = outside.path().join("plain-dir/inner");
        std::fs::create_dir_all(&project_dir).unwrap();
        let result = start(&project_dir).await;
        assert_eq!(result["auto_scoped"], true);
        assert!(result.get("scope_dir").is_none());
        assert!(project_dir.join(".memd/project_scope.json").exists());
        assert!(!outside.path().join("plain-dir/.memd").exists());
    }

    #[tokio::test]
    async fn loose_folder_below_home_scoping() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (home, folder) = home_with_a_scope_and_a_loose_folder(&root);
        let data = tempdir().unwrap();
        let store = open_test_store(data.path());
        seed_fact(&store, "home_tenant", "home_project").await;

        // 1. Loose folder below home does not adopt home's scope.
        let empty_res = start_below(&store, &folder, &home).await;
        assert_eq!(empty_res["skipped"], "no_stored_facts");
        assert_eq!(empty_res["tenant_id"], "alice");
        assert_eq!(empty_res["project_id"], "my_folder");
        assert!(empty_res.get("scope_dir").is_none(), "{empty_res}");
        assert!(!folder.join(".memd").exists());
        assert!(!folder.join("memory.md").exists());

        // 2. Even an intermediate scope outside any repo (Downloads) is ignored by session-start.
        write_scope(&home.join("Downloads"), "mid_tenant", "mid_project");
        seed_fact(&store, "mid_tenant", "mid_project").await;
        let mid_res = start_below(&store, &folder, &home).await;
        assert_eq!(mid_res["skipped"], "no_stored_facts");
        assert_eq!(mid_res["project_id"], "my_folder");

        // 3. Once the loose folder itself has stored facts, it gets its own scope and memory.md.
        seed_fact(&store, "alice", "my_folder").await;
        let own_res = start_below(&store, &folder, &home).await;
        assert_eq!(own_res["auto_scoped"], true);
        let scope = read_scope_json(&folder);
        assert_eq!(scope["tenant_id"], "alice");
        assert_eq!(scope["project_id"], "my_folder");
        assert!(folder.join("memory.md").exists());
        assert!(!home.join("memory.md").exists());

        // 4. Starting directly in home uses home's own explicit scope.
        let home_res = start_below(&store, &home, &home).await;
        assert!(home_res.get("skipped").is_none(), "{home_res}");
        assert_eq!(home_res["auto_scoped"], false);
        assert!(home.join("memory.md").exists());
    }

    #[tokio::test]
    async fn subdirectory_scope_inheritance_precedence_and_root_creation() {
        // 1. Unscoped repo creates scope at root when started from nested subdir.
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("Fresh-Repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let deep = root.join("review/deep");
        std::fs::create_dir_all(&deep).unwrap();
        let created = start(&deep).await;
        assert_eq!(created["auto_scoped"], true);
        assert_eq!(created["scope_dir"], root.display().to_string());
        assert_eq!(read_scope_json(&root)["tenant_id"], "alice");
        assert_eq!(read_scope_json(&root)["project_id"], "fresh_repo");
        assert!(!root.join("review/.memd").exists());
        assert!(!deep.join(".memd").exists());
        assert!(deep.join("memory.md").exists());

        // 2. Subdirectory inherits repo root scope.
        let review = root.join("review");
        let inherited = start(&review).await;
        assert_eq!(inherited["auto_scoped"], false);
        assert_eq!(inherited["scope_dir"], root.display().to_string());
        assert_eq!(inherited["memory_md"]["tenant_id"], "alice");
        assert_eq!(inherited["memory_md"]["project_id"], "fresh_repo");
        assert!(!review.join(".memd").exists());
        assert!(review.join("memory.md").exists());

        // 3. Nearest ancestor scope overrides repo root scope.
        let sub = root.join("sub");
        write_scope(&sub, "alice", "sub_project");
        let sub_deep = sub.join("deep");
        std::fs::create_dir_all(&sub_deep).unwrap();
        let nearest = start(&sub_deep).await;
        assert_eq!(nearest["scope_dir"], sub.display().to_string());
        assert_eq!(nearest["memory_md"]["project_id"], "sub_project");
        assert!(!sub_deep.join(".memd").exists());
    }

    #[tokio::test]
    async fn subdirectory_dirty_count_and_consolidation_watermark() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("repo-root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        write_scope(&root, "alice", "repo");
        let review = root.join("review");
        std::fs::create_dir_all(&review).unwrap();
        let data = tempdir().unwrap();
        let store = open_test_store(data.path());
        add_unconsolidated_chunks(&store, "repo", MIN_REGION + 2).await;

        let at_root = start_in(&store, &root).await;
        let in_subdir = start_in(&store, &review).await;
        assert_eq!(at_root["dirty_count"], MIN_REGION + 2);
        assert_eq!(in_subdir["dirty_count"], at_root["dirty_count"]);
        assert_eq!(entries(&review), ["memory.md"]);

        // Honours the repository consolidation watermark at root.
        std::fs::create_dir_all(root.join(".memd/data")).unwrap();
        std::fs::write(
            root.join(".memd/data/consolidate.state.json"),
            format!("{{\"last_consolidation_ms\": {}}}", i64::MAX / 2),
        )
        .unwrap();
        let after_watermark = start_in(&store, &review).await;
        assert_eq!(after_watermark["dirty_count"], 0);
        assert!(!review.join(".memd").exists());
    }

    #[tokio::test]
    async fn linked_worktree_inherits_main_or_worktree_scope() {
        // 1. Linked worktree root (inside_main true/false) inherits main checkout scope.
        for inside_main in [true, false] {
            let tmp = tempdir().unwrap();
            let (main, worktree) = linked_worktree_at(tmp.path(), inside_main);
            write_scope(&main, "custom_tenant", "custom_project");

            let result = start(&worktree).await;
            assert_eq!(result["auto_scoped"], false, "inside_main={inside_main}");
            assert_eq!(result["scope_dir"], main.display().to_string());
            assert_eq!(result["memory_md"]["tenant_id"], "custom_tenant");
            assert_eq!(result["memory_md"]["project_id"], "custom_project");
            assert!(!worktree.join(".memd").exists());
            assert!(worktree.join("memory.md").exists());
        }

        // 2. Subdirectory of unscoped worktree inherits main checkout scope.
        let tmp = tempdir().unwrap();
        let (main, worktree) = linked_worktree_at(tmp.path(), false);
        write_scope(&main, "custom_tenant", "custom_project");
        let sub = worktree.join("review");
        std::fs::create_dir_all(&sub).unwrap();
        let inherited = start(&sub).await;
        assert_eq!(inherited["scope_dir"], main.display().to_string());
        assert_eq!(inherited["memory_md"]["project_id"], "custom_project");
        assert!(!sub.join(".memd").exists());
        assert!(!worktree.join(".memd").exists());

        // 3. Subdirectory of scoped worktree inherits worktree scope over main checkout.
        write_scope(&worktree, "alice", "worktree_project");
        let overridden = start(&sub).await;
        assert_eq!(overridden["scope_dir"], worktree.display().to_string());
        assert_eq!(overridden["memory_md"]["project_id"], "worktree_project");
        assert!(!sub.join(".memd").exists());
    }

    #[tokio::test]
    async fn linked_worktree_with_unscoped_main_creates_scope_at_main() {
        for inside_main in [true, false] {
            let tmp = tempdir().unwrap();
            let (main, worktree) = linked_worktree_at(tmp.path(), inside_main);
            let sub = worktree.join("review");
            std::fs::create_dir_all(&sub).unwrap();

            let expected_project = if inside_main { "my_repo" } else { "main_repo" };
            for dir in [&worktree, &sub] {
                let result = start(dir).await;
                assert_eq!(result["scope_dir"], main.display().to_string());
                assert_eq!(read_scope_json(&main)["project_id"], expected_project);
                assert!(
                    !worktree.join(".memd").exists(),
                    "inside_main={inside_main}"
                );
                assert!(!sub.join(".memd").exists());
            }
        }
    }

    #[tokio::test]
    async fn worktree_security_forged_or_missing_backpointer() {
        // 1. Forged worktree pointer cannot hijack victim repo scope.
        let tmp = tempdir().unwrap();
        let victim = tmp.path().join("victim");
        let admin = victim.join(".git/worktrees/x");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let real_worktree = tmp.path().join("real-worktree");
        std::fs::write(
            admin.join("gitdir"),
            format!("{}/.git\n", real_worktree.display()),
        )
        .unwrap();
        write_scope(&victim, "alice", "victim_project");
        let attacker = tmp.path().join("attacker");
        std::fs::create_dir_all(&attacker).unwrap();
        std::fs::write(
            attacker.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();

        assert_eq!(main_checkout_of_linked_worktree(&attacker), None);
        let result = start(&attacker).await;
        assert_eq!(result["auto_scoped"], true);
        assert!(result.get("scope_dir").is_none());
        assert_eq!(read_scope_json(&attacker)["project_id"], "attacker");
        assert_eq!(read_scope_json(&victim)["project_id"], "victim_project");

        // 2. Removing admin gitdir back-pointer unlinks a valid worktree.
        let wt_tmp = tempdir().unwrap();
        let (main, worktree) = linked_worktree_at(wt_tmp.path(), false);
        assert_eq!(
            main_checkout_of_linked_worktree(&worktree).as_deref(),
            Some(main.as_path())
        );
        std::fs::remove_file(main.join(".git/worktrees/sibling-wt/gitdir")).unwrap();
        assert_eq!(main_checkout_of_linked_worktree(&worktree), None);
    }

    #[tokio::test]
    async fn nested_independent_repo_and_submodule_keep_own_scope() {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let module_git = parent.join(".git/modules/sub");
        std::fs::create_dir_all(&module_git).unwrap();
        write_scope(&parent, "alice", "parent_project");

        // Nested independent git repository.
        let child = parent.join("vendor/child");
        std::fs::create_dir_all(child.join(".git")).unwrap();
        let child_res = start(&child).await;
        assert_eq!(child_res["auto_scoped"], true);
        assert!(child_res.get("scope_dir").is_none());
        assert_eq!(read_scope_json(&child)["project_id"], "child");
        assert_eq!(read_scope_json(&parent)["project_id"], "parent_project");

        // Submodule (`.git` file pointing into `.git/modules/...`).
        let submodule = parent.join("Sub-Module");
        std::fs::create_dir_all(&submodule).unwrap();
        std::fs::write(
            submodule.join(".git"),
            format!("gitdir: {}\n", module_git.display()),
        )
        .unwrap();
        let sub_res = start(&submodule).await;
        assert_eq!(sub_res["auto_scoped"], true);
        assert!(sub_res.get("scope_dir").is_none());
        assert_eq!(read_scope_json(&submodule)["project_id"], "sub_module");
    }

    #[tokio::test]
    async fn path_resolution_parent_components_symlinks_and_repo_dir() {
        // 1. `..` components resolve cleanly without pulling into wrong repo.
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("b");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write_scope(&repo, "alice", "repo_b");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let res = start(&repo.join("../other")).await;
        assert_eq!(res["auto_scoped"], true);
        assert!(res.get("scope_dir").is_none());
        assert_eq!(read_scope_json(&other)["project_id"], "other");
        assert!(other.join("memory.md").exists());
        assert!(!repo.join("memory.md").exists());

        // 2. Symlink + `..` follows kernel resolution (`a/link/../src` -> `b/repo/src`).
        let sym_tmp = tempdir().unwrap();
        let root = sym_tmp.path().canonicalize().unwrap();
        let b_repo = root.join("b/repo");
        std::fs::create_dir_all(b_repo.join(".git")).unwrap();
        std::fs::create_dir_all(b_repo.join("sub")).unwrap();
        std::fs::create_dir_all(b_repo.join("src")).unwrap();
        write_scope(&b_repo, "alice", "repo_b");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::os::unix::fs::symlink(b_repo.join("sub"), root.join("a/link")).unwrap();
        let sym_res = start(&root.join("a/link/../src")).await;
        assert_eq!(sym_res["scope_dir"], b_repo.display().to_string());
        assert_eq!(sym_res["memory_md"]["project_id"], "repo_b");
        assert!(b_repo.join("src/memory.md").exists());
        assert!(!root.join("a/src").exists());

        // 3. repo_dir_for returns active checkout below root only.
        let rd_tmp = tempdir().unwrap();
        let rd_root = rd_tmp.path().canonicalize().unwrap();
        let (main, worktree) = linked_worktree_at(&rd_root, false);
        let wt_sub = worktree.join("review");
        std::fs::create_dir_all(&wt_sub).unwrap();
        let plain = rd_root.join("plain-repo");
        std::fs::create_dir_all(plain.join(".git")).unwrap();
        std::fs::create_dir_all(plain.join("sub")).unwrap();

        let wt_repo = locate_repository(&wt_sub, None, &owned_by_current_user);
        assert_eq!(
            repo_dir_for(&wt_sub, wt_repo.as_ref()).as_deref(),
            Some(worktree.as_path())
        );
        assert_ne!(
            Some(main.as_path()),
            repo_dir_for(&wt_sub, wt_repo.as_ref()).as_deref()
        );
        let at_wt_root = locate_repository(&worktree, None, &owned_by_current_user);
        assert_eq!(repo_dir_for(&worktree, at_wt_root.as_ref()), None);
        let sub_plain = plain.join("sub");
        let plain_repo = locate_repository(&sub_plain, None, &owned_by_current_user);
        assert_eq!(
            repo_dir_for(&sub_plain, plain_repo.as_ref()).as_deref(),
            Some(plain.as_path())
        );
        assert_eq!(repo_dir_for(&rd_root, None), None);
    }

    #[tokio::test]
    async fn content_gating_empty_and_first_fact_transitions() {
        // 1. Unscoped repo with no facts creates nothing; adding first fact creates scope + memory.md.
        let tmp = tempdir().unwrap();
        let (repo, sub) = repository_with_subdirectory(tmp.path());
        let data = tempdir().unwrap();
        let store = open_test_store(data.path());

        let before = start_in(&store, &sub).await;
        assert_eq!(before["skipped"], "no_stored_facts");
        assert_eq!(before["tenant_id"], "alice");
        assert_eq!(before["project_id"], "fresh_repo");
        assert!(before.get("memory_md").is_none());
        assert_eq!(entries(&repo), [".git", "review"]);
        assert_eq!(entries(&sub), Vec::<std::ffi::OsString>::new());

        add_unconsolidated_chunks(&store, "fresh_repo", 1).await;
        let after = start_in(&store, &sub).await;
        assert_eq!(after["auto_scoped"], true);
        assert_eq!(after["scope_dir"], repo.display().to_string());
        assert_eq!(read_scope_json(&repo)["project_id"], "fresh_repo");
        assert!(sub.join("memory.md").exists());
        assert!(!sub.join(".memd").exists());

        // 2. Existing scope with empty project preserves existing memory.md and writes no new one.
        let empty_tmp = tempdir().unwrap();
        let (empty_repo, empty_sub) = repository_with_subdirectory(empty_tmp.path());
        write_scope(&empty_repo, "alice", "empty_project");
        std::fs::write(empty_sub.join("memory.md"), "keep existing memory\n").unwrap();
        let res = start_empty(&empty_sub).await;
        assert_eq!(res["skipped"], "no_stored_facts");
        assert_eq!(res["tenant_id"], "alice");
        assert_eq!(res["project_id"], "empty_project");
        assert_eq!(res["scope_dir"], empty_repo.display().to_string());
        assert_eq!(
            std::fs::read_to_string(empty_sub.join("memory.md")).unwrap(),
            "keep existing memory\n"
        );
        let fresh = empty_repo.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let again = start_empty(&fresh).await;
        assert_eq!(again["skipped"], "no_stored_facts");
        assert!(!fresh.join("memory.md").exists());
    }

    #[tokio::test]
    async fn experience_case_counts_as_stored_content() {
        for compact in [false, true] {
            let tmp = tempdir().unwrap();
            let (repo, sub) = repository_with_subdirectory(tmp.path());
            write_scope(&repo, "alice", "case_project");
            let data = tempdir().unwrap();
            let store = open_test_store(data.path());
            let case = CaseFile::parse(
                json!({
                    "problem": "startup is slow",
                    "symptoms": ["slow startup"],
                    "failed": ["restarted the daemon"],
                    "fix": "Apply the case_project workaround before launching.",
                    "check": {"method": "observed", "result": "startup took under a second"},
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            record_case(
                &store,
                ExperienceContext {
                    tenant_id: TenantId::new("alice").unwrap(),
                    project_id: ProjectId::from("case_project"),
                    agent_id: Some("session-start-test".to_string()),
                    session_id: None,
                    observed_at_ms: Some(1_800_000_000_000),
                    provenance: Default::default(),
                },
                case,
                None,
                compact,
            )
            .await
            .unwrap();

            let result = start_in(&store, &sub).await;
            assert!(
                result.get("skipped").is_none(),
                "compact={compact}: {result}"
            );
            assert!(sub.join("memory.md").exists(), "compact={compact}");
        }
    }

    #[tokio::test]
    async fn session_start_uses_central_exposure_ledger() {
        let data = tempdir().unwrap();
        let project = tempdir().unwrap();
        let mut config = PersistentStoreConfig {
            data_dir: data.path().to_path_buf(),
            enable_dense_search: false,
            enable_hybrid_search: false,
            backfill_hnsw_on_startup: false,
            ..Default::default()
        };
        let store = PersistentStore::open(config.clone()).unwrap();
        let tenant = TenantId::new("central_tenant").unwrap();
        let project_id = "central_project";
        let chunk_id = store
            .add(
                MemoryChunk::new(
                    tenant.clone(),
                    "Validation: central-only exposure keeps an old startup fact active. \
                     Agent action: Verify session-start reads the store exposure ledger.",
                    ChunkType::Summary,
                )
                .with_project(ProjectId::from(project_id))
                .with_tags(vec!["kind:evidence".to_string()]),
            )
            .await
            .unwrap();
        store
            .metadata()
            .force_timestamp_created(&chunk_id, 1)
            .unwrap();
        record_hits_to_data_dir(
            data.path(),
            &[HitRecord {
                ts_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
                chunk_id: chunk_id.to_string(),
                tenant_id: tenant.to_string(),
                project_id: Some(project_id.to_string()),
                query_mode: "generic".to_string(),
                rank: 1,
                score: 1.0,
                rendered: true,
            }],
        );
        write_scope(project.path(), tenant.as_str(), project_id);
        drop(store);
        config.read_only = true;
        let store = PersistentStore::open(config).unwrap();

        run_session_start_inner(
            &store,
            SessionStartOptions {
                project_dir: project.path().to_path_buf(),
            },
            enabled_inputs("ignored"),
        )
        .await
        .unwrap();

        let rendered = std::fs::read_to_string(project.path().join("memory.md")).unwrap();
        assert!(rendered.contains(&chunk_id.to_string()), "{rendered}");
        assert!(
            rendered.contains("priority: `14.0`"),
            "central exposure should prevent the old-chunk penalty:\n{rendered}"
        );
    }
}
