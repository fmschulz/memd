use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::args::{CliCommand, ProjectScopeConfig};
use super::paths::absolutize_project_dir;
use super::session_start::PendingScope;
use crate::error::{MemdError, Result};

/// Tells whether the current user owns the entry at a path. memd trusts a
/// repository, a scope file and a scope directory only when it does, as git
/// does since CVE-2022-24765: another user's `/tmp/.git` must not make `/tmp`
/// a project. A test cannot change the owner of a file, so callers take the
/// rule as a parameter and a test passes its own.
pub(super) type Owns = dyn Fn(&Path) -> bool + Send + Sync;

/// True when the effective user of this process owns the entry at `path`. The
/// entry itself counts: a symlink is not followed. A missing entry is not owned.
#[cfg(unix)]
pub(super) fn owned_by_current_user(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.uid() == euid)
}

/// Other platforms have no owner test: every entry counts as owned.
#[cfg(not(unix))]
pub(super) fn owned_by_current_user(_path: &Path) -> bool {
    true
}

#[derive(Default)]
pub(super) struct OperationScopeCache {
    loaded: bool,
    scope: Option<ProjectScopeConfig>,
    error: Option<String>,
}

impl OperationScopeCache {
    pub(super) fn disabled() -> Self {
        Self {
            loaded: true,
            scope: None,
            error: None,
        }
    }
}

/// Find the project scope that governs `start`.
///
/// Walks from `start` up to `$HOME`. A directory with no scope file of its own
/// that is a linked worktree also offers the scope of its main checkout,
/// before the walk continues upward, so a worktree outside the main checkout
/// shares the repository's scope.
///
/// The walk stops at the root of the git repository that encloses `start`
/// (after the main checkout of a linked worktree): a scope above a
/// repository, such as one in the home directory, never becomes the project
/// of a repository. Outside any repository the walk runs to `$HOME`, so the
/// scope in the home folder serves a read in every folder below it. A first
/// write does not borrow it (see [`find_scope_for_first_write`]).
pub(super) fn find_project_scope(start: &Path) -> Result<Option<ProjectScopeConfig>> {
    find_project_scope_with_home(start, canonical_home().as_deref(), &owned_by_current_user)
}

fn find_project_scope_with_home(
    start: &Path,
    home: Option<&Path>,
    owns: &Owns,
) -> Result<Option<ProjectScopeConfig>> {
    scope_of(locate_project_scope_with_home(start, home, owns)?)
}

/// The scope that a first write in `start` finds. The walk is the one of
/// [`find_project_scope`], except that the scope in the home folder serves
/// only the home folder itself. A folder below home that has no scope of its
/// own, outside a repository, is a project of its own: its first write plans
/// and publishes the scope of that folder instead of storing under the home
/// project.
fn find_scope_for_first_write(
    start: &Path,
    home: Option<&Path>,
    owns: &Owns,
) -> Result<Option<ProjectScopeConfig>> {
    scope_of(locate_project_scope_for(start, home, owns, false)?)
}

fn scope_of(located: LocatedScope) -> Result<Option<ProjectScopeConfig>> {
    match located {
        LocatedScope::Found { scope, .. } => Ok(Some(scope)),
        LocatedScope::Missing { .. } => Ok(None),
        LocatedScope::Invalid(invalid) => Err(invalid.error),
    }
}

/// [`find_project_scope`] that also says which scope file it found, or which
/// invalid one stopped the walk.
pub(super) fn locate_project_scope_with_home(
    start: &Path,
    home: Option<&Path>,
    owns: &Owns,
) -> Result<LocatedScope> {
    locate_project_scope_for(start, home, owns, true)
}

/// The walk of [`find_project_scope`]. With `home_serves_below` false, the
/// scope in the home folder counts only when `start` is the home folder.
fn locate_project_scope_for(
    start: &Path,
    home: Option<&Path>,
    owns: &Owns,
    home_serves_below: bool,
) -> Result<LocatedScope> {
    let start = absolutize_project_dir(start)?;
    let repository = enclosing_repository(&start, home, owns);
    let mut not_owned = Vec::new();

    for dir in start.ancestors() {
        if !home_serves_below && home == Some(dir) && dir != start {
            // The walk reached home from below, and home is its last stop.
            break;
        }
        let own = read_scope_file_at(dir, owns, &mut not_owned);
        let main_checkout = match &own {
            Ok(None) => trusted_main_checkout(dir, owns),
            _ => None,
        };
        let found = match own {
            Ok(Some(found)) => Some(found),
            Ok(None) => match main_checkout
                .as_deref()
                .map(|main| read_scope_file_at(main, owns, &mut not_owned))
            {
                Some(Ok(found)) => found,
                Some(Err(invalid)) => return Ok(LocatedScope::Invalid(invalid)),
                None => None,
            },
            Err(invalid) => return Ok(LocatedScope::Invalid(invalid)),
        };
        if let Some((path, scope)) = found {
            return Ok(LocatedScope::Found { path, scope });
        }
        if home == Some(dir) || repository.as_ref().is_some_and(|r| r.repo_root == dir) {
            break;
        }
    }

    Ok(LocatedScope::Missing { not_owned })
}

/// The canonical home directory, when it resolves.
pub(super) fn canonical_home() -> Option<PathBuf> {
    dirs::home_dir().and_then(|home| home.canonicalize().ok())
}

/// True for the filesystem root and the home directory. A scope there would
/// cover every descendant. Both arguments must be canonical.
pub(super) fn is_unsafe_scope_root(canonical: &Path, home: Option<&Path>) -> bool {
    canonical.parent().is_none() || home == Some(canonical)
}

/// The git repository that encloses a directory.
#[derive(Debug)]
pub(super) struct Repository {
    /// The nearest directory at or above the directory with a `.git`.
    pub(super) repo_root: PathBuf,
    /// For a linked worktree, the main checkout that its main repository
    /// confirms.
    pub(super) main_checkout: Option<PathBuf>,
}

impl Repository {
    /// The directory that owns the repository's scope: the main checkout of a
    /// linked worktree, else the repository root.
    pub(super) fn root(&self) -> &Path {
        self.main_checkout.as_deref().unwrap_or(&self.repo_root)
    }

    /// True when a `.memd-skip` marker at the root or main checkout opts the
    /// whole repository out.
    pub(super) fn opted_out(&self) -> bool {
        [self.repo_root.as_path(), self.root()]
            .iter()
            .any(|dir| dir.join(".memd-skip").exists())
    }
}

/// The repository that encloses `dir`, if any: the nearest `.git` file or
/// directory at or above `dir` marks its root. The current user must own the
/// directory and its `.git` entry. An ancestor whose `.git` fails that test
/// counts as having no `.git`, and the search goes on upward. A repository
/// whose root, or main checkout, is unsafe (home or `/`), or whose main
/// checkout the current user does not own, is ignored. `home` must be
/// canonical. Reads files only and never runs `git`.
pub(super) fn enclosing_repository(
    dir: &Path,
    home: Option<&Path>,
    owns: &Owns,
) -> Option<Repository> {
    let repo_root = dir
        .ancestors()
        .find(|dir| dir.join(".git").symlink_metadata().is_ok() && owns_checkout(dir, owns))?;
    let repository = Repository {
        repo_root: repo_root.to_path_buf(),
        main_checkout: main_checkout_of_linked_worktree(repo_root),
    };
    let main_checkout_trusted = repository
        .main_checkout
        .as_deref()
        .is_none_or(|main| owns_checkout(main, owns));
    let unsafe_root = repository
        .root()
        .canonicalize()
        .map_or(true, |canonical| is_unsafe_scope_root(&canonical, home));
    (main_checkout_trusted && !unsafe_root).then_some(repository)
}

/// True when the current user owns the directory and its `.git` entry.
fn owns_checkout(dir: &Path, owns: &Owns) -> bool {
    owns(dir) && owns(&dir.join(".git"))
}

/// The `.memd` directory of `dir`, or its file `name`, when it exists and the
/// current user cannot trust it: the user does not own `dir`, `.memd` or the
/// file, or `.memd` or the file is a symlink. The owner of `dir` can rename
/// `.memd`, and the owner of a symlink's target can change what it holds, so
/// neither counts. A reader treats that entry as missing and never opens it.
/// Every reader of a scope file calls this before it reads, and a publish calls
/// it before it writes. The directory comes first, because a foreign `.memd`
/// with mode 700 would fail the read of the file inside it. An entry that does
/// not exist is not reported, so a foreign `dir` without `.memd` yields `None`.
pub(super) fn foreign_scope_entry(dir: &Path, name: &str, owns: &Owns) -> Option<PathBuf> {
    let memd_dir = dir.join(".memd");
    let file = memd_dir.join(name);
    // A path through a symlink is checked at its target too: the owner of the
    // target directory can rename `.memd`.
    let dir_trusted = owns(dir) && dir.canonicalize().is_ok_and(|target| owns(&target));
    [memd_dir, file].into_iter().find(|entry| {
        entry
            .symlink_metadata()
            .is_ok_and(|metadata| !dir_trusted || metadata.file_type().is_symlink() || !owns(entry))
    })
}

/// Read `dir/.memd/project_scope.json`. A missing file is `None`. So is a file,
/// or a `.memd` directory, that the current user does not own (see
/// [`foreign_scope_entry`]): it is pushed to `not_owned` and never read. A file
/// that the user owns and that cannot be read or parsed is an error, because
/// silently falling through to a parent scope would route flagless writes into
/// the wrong tenant or project.
fn read_scope_file_at(
    dir: &Path,
    owns: &Owns,
    not_owned: &mut Vec<PathBuf>,
) -> std::result::Result<Option<(PathBuf, ProjectScopeConfig)>, Box<ScopeFileError>> {
    if let Some(entry) = foreign_scope_entry(dir, "project_scope.json", owns) {
        not_owned.push(entry);
        return Ok(None);
    }
    let scope_path = dir.join(".memd").join("project_scope.json");
    let text = match std::fs::read_to_string(&scope_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let message = format!(
                "unable to read {}: {error}; fix its permissions or pass --tenant-id explicitly",
                scope_path.display()
            );
            return Err(Box::new(ScopeFileError {
                path: scope_path,
                malformed: false,
                error: MemdError::ValidationError(message),
            }));
        }
    };
    match serde_json::from_str::<ProjectScopeConfig>(&text) {
        Ok(scope) => Ok(Some((scope_path, scope))),
        Err(err) => {
            let message = format!(
                "malformed {}: {err}; repair this scope file or run memd init with explicit --tenant-id and --project-id for {}",
                scope_path.display(),
                dir.display()
            );
            Err(Box::new(ScopeFileError {
                path: scope_path,
                malformed: true,
                error: MemdError::ValidationError(message),
            }))
        }
    }
}

/// A scope file that exists but cannot be read or parsed.
#[derive(Debug)]
pub(super) struct ScopeFileError {
    pub(super) path: PathBuf,
    /// True when the file was read but is not valid scope JSON.
    pub(super) malformed: bool,
    pub(super) error: MemdError,
}

/// Where [`locate_project_scope`] found the scope that governs a directory.
#[derive(Debug)]
pub(super) enum LocatedScope {
    Found {
        path: PathBuf,
        scope: ProjectScopeConfig,
    },
    /// No scope file. `not_owned` lists the entries the walk ignored because
    /// another user owns them.
    Missing {
        not_owned: Vec<PathBuf>,
    },
    Invalid(Box<ScopeFileError>),
}

/// The main checkout directory when `project_dir` is a linked git worktree.
///
/// A linked worktree has a `.git` file holding `gitdir: <admin dir>`. The admin
/// dir has a `commondir` file that points at the main `.git` directory, whose
/// parent is the main checkout. The admin dir also records the worktree's
/// `.git` file in its `gitdir` file. That back-pointer must resolve to this
/// directory's `.git`, so a crafted `.git` file cannot claim another
/// repository. The admin dir itself must be `<common dir>/worktrees/<name>`,
/// so an admin dir outside the repository it names is refused too. A `.git`
/// that is a symlink is refused. This reads files only and never runs `git`.
/// Plain repos, submodules (no `commondir`), bare-repo worktrees (common dir
/// not named `.git`), forged pointers, and unreadable files all return `None`.
pub(super) fn main_checkout_of_linked_worktree(project_dir: &Path) -> Option<PathBuf> {
    let dot_git = project_dir.join(".git");
    if !dot_git.symlink_metadata().ok()?.file_type().is_file() {
        return None;
    }
    let pointer = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = pointer
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))?;
    let admin_dir = project_dir.join(gitdir.trim());
    let back_pointer = std::fs::read_to_string(admin_dir.join("gitdir")).ok()?;
    let recorded = admin_dir.join(back_pointer.trim()).canonicalize().ok()?;
    if recorded != dot_git.canonicalize().ok()? {
        return None;
    }
    let commondir = std::fs::read_to_string(admin_dir.join("commondir")).ok()?;
    let common_dir = admin_dir.join(commondir.trim()).canonicalize().ok()?;
    if common_dir.file_name()? != ".git" {
        return None;
    }
    // The admin dir must live in the worktrees directory of the repository it
    // names; otherwise the claim is not the repository's own record.
    if admin_dir.canonicalize().ok()?.parent()? != common_dir.join("worktrees") {
        return None;
    }
    common_dir.parent().map(Path::to_path_buf)
}

/// [`main_checkout_of_linked_worktree`] for the current user: the pointers of a
/// worktree name a main checkout only when the user owns that directory and
/// its `.git`. A pointer to another user's checkout is rejected, so it can
/// neither supply a scope nor choose the project id.
pub(super) fn trusted_main_checkout(project_dir: &Path, owns: &Owns) -> Option<PathBuf> {
    // The worktree's own `.git` pointer names the main checkout, so its owner
    // must be trusted too, not only the checkout it names.
    if !owns_checkout(project_dir, owns) {
        return None;
    }
    main_checkout_of_linked_worktree(project_dir).filter(|main| owns_checkout(main, owns))
}

fn scope_missing_error(cwd: &Path) -> MemdError {
    MemdError::ValidationError(format!(
        "no --tenant-id given and no .memd/project_scope.json found upward from {}; this command needs an existing scope: the first `memd add` creates it, or pass --tenant-id",
        cwd.display()
    ))
}

pub(super) fn resolve_required(
    start: &Path,
    tenant: Option<String>,
    project: Option<String>,
) -> Result<(String, Option<String>)> {
    // The scope file is consulted only when --tenant-id is absent. An explicit
    // tenant targets that tenant directly; we never borrow the scope's
    // project_id for a different (or even the same) explicitly named tenant,
    // because that silently narrows broad lookups to an unrelated project.
    if let Some(tenant_id) = tenant {
        return Ok((tenant_id, project));
    }
    let scope = find_project_scope(start)?;
    let tenant_id = scope
        .as_ref()
        .map(|scope| scope.tenant_id.clone())
        .ok_or_else(|| scope_missing_error(start))?;
    let project_id = project.or_else(|| scope.and_then(|scope| scope.project_id));
    Ok((tenant_id, project_id))
}

/// Plan the scope of a directory that has none. The commands that write and the
/// commands that read share this plan, so both use the same ids; a writer
/// publishes the pending scope afterwards, a reader ignores it. A refusal
/// becomes an error that says why.
fn plan_scope(
    start: &Path,
    inputs: &super::session_start::AutoScopeInputs,
) -> Result<(String, Option<String>, Option<PendingScope>)> {
    match super::session_start::plan_scope_for_first_write(start, inputs)? {
        Ok(((tenant_id, project_id), pending)) => Ok((tenant_id, project_id, pending)),
        Err(refusal) => Err(MemdError::ValidationError(format!(
            "no --tenant-id given and no .memd/project_scope.json found upward from {}; no scope can be planned here: {}; pass --tenant-id",
            start.display(),
            super::session_start::refusal_reason(&refusal)
        ))),
    }
}

/// [`resolve_required`] for a command that writes. When no tenant is given and
/// no scope serves the folder, the first write plans the scope the way
/// `session-start` would (at the repository root, else in the directory; unsafe
/// roots, directories of another user, `.memd-skip` and `MEMD_AUTO_SCOPE=0`
/// honoured) and writes under it. The scope in the home folder serves only the
/// home folder itself, so a folder below home, outside a repository and
/// without a scope of its own, gets its own. Nothing is created here: the
/// caller publishes the returned [`PendingScope`] once the command succeeded.
/// When planning is refused, the error says why.
fn resolve_for_write(
    start: &Path,
    tenant: Option<String>,
    project: Option<String>,
    inputs: &super::session_start::AutoScopeInputs,
) -> Result<(String, Option<String>, Option<PendingScope>)> {
    if let Some(tenant_id) = tenant {
        return Ok((tenant_id, project, None));
    }
    let scope = find_scope_for_first_write(start, inputs.home.as_deref(), inputs.owns.as_ref())?;
    match scope {
        Some(scope) => Ok((scope.tenant_id, project.or(scope.project_id), None)),
        None => {
            let (tenant_id, scope_project, pending) = plan_scope(start, inputs)?;
            Ok((tenant_id, project.or(scope_project), pending))
        }
    }
}

/// [`resolve_required`] for a command that only reads. With no scope in reach
/// it uses the planned scope (the ids a first write would publish) and creates
/// nothing, so a read in a project without content finds nothing instead of
/// failing, and finds the rows that another checkout stored under the same
/// ids. When planning is refused, the error says why.
fn resolve_for_read(
    start: &Path,
    tenant: Option<String>,
    project: Option<String>,
    inputs: &super::session_start::AutoScopeInputs,
) -> Result<(String, Option<String>)> {
    if let Some(tenant_id) = tenant {
        return Ok((tenant_id, project));
    }
    let scope = find_project_scope_with_home(start, inputs.home.as_deref(), inputs.owns.as_ref())?;
    match scope {
        Some(scope) => Ok((scope.tenant_id, project.or(scope.project_id))),
        None => {
            let (tenant_id, scope_project, _unpublished) = plan_scope(start, inputs)?;
            Ok((tenant_id, project.or(scope_project)))
        }
    }
}

pub(super) fn resolve_optional(
    start: &Path,
    tenant: Option<String>,
    project: Option<String>,
) -> Result<(Option<String>, Option<String>)> {
    // Same unit semantics as resolve_required: an explicit tenant suppresses
    // scope-file lookup so it never inherits an unrelated project_id.
    if let Some(tenant_id) = tenant {
        return Ok((Some(tenant_id), project));
    }
    let scope = find_project_scope(start)?;
    let tenant_id = scope.as_ref().map(|scope| scope.tenant_id.clone());
    let project_id = project.or_else(|| scope.and_then(|scope| scope.project_id));
    Ok((tenant_id, project_id))
}

pub(super) fn require_tenant(tenant: Option<String>) -> Result<String> {
    tenant.ok_or_else(|| scope_missing_error(&current_dir()))
}

fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub(super) fn apply_operation_scope(
    arguments: Value,
    cache: &mut OperationScopeCache,
) -> Result<Value> {
    apply_operation_scope_at(&current_dir(), arguments, cache)
}

pub(super) fn apply_operation_scope_at(
    start: &Path,
    arguments: Value,
    cache: &mut OperationScopeCache,
) -> Result<Value> {
    if arguments
        .as_object()
        .and_then(|object| object.get("tenant_id"))
        .is_some_and(|tenant_id| !tenant_id.is_null())
    {
        // An explicit tenant must not inherit the repository project, matching
        // the typed CLI's cross-project footgun guard.
        return Ok(arguments);
    }

    if !cache.loaded {
        cache.loaded = true;
        match find_project_scope(start) {
            Ok(scope) => cache.scope = scope,
            Err(error) => {
                cache.error = Some(match &error {
                    MemdError::ValidationError(message) => message.clone(),
                    _ => error.to_string(),
                });
                return Err(error);
            }
        }
    }
    if let Some(error) = cache.error.as_ref() {
        return Err(MemdError::ValidationError(error.clone()));
    }
    let Some(scope) = cache.scope.as_ref() else {
        return Ok(arguments);
    };

    let mut object = match arguments {
        Value::Object(object) => object,
        Value::Null => Map::new(),
        _ => {
            return Err(MemdError::ValidationError(
                "operation arguments must be a JSON object".to_string(),
            ))
        }
    };
    object.insert(
        "tenant_id".to_string(),
        Value::String(scope.tenant_id.clone()),
    );
    if !object.contains_key("project_id") {
        if let Some(project_id) = scope.project_id.as_ref() {
            object.insert("project_id".to_string(), Value::String(project_id.clone()));
        }
    }
    Ok(Value::Object(object))
}

/// Fill the tenant and project of `cmd` from the scope. A flagless first write
/// with no scope in reach returns the scope to publish after the command
/// succeeded (see [`PendingScope`]); every other command returns `None`.
pub fn resolve_command_scope(cmd: &mut CliCommand) -> Result<Option<PendingScope>> {
    resolve_command_scope_at(
        &current_dir(),
        cmd,
        &super::session_start::AutoScopeInputs::from_env(),
    )
}

fn resolve_command_scope_at(
    cwd: &Path,
    cmd: &mut CliCommand,
    inputs: &super::session_start::AutoScopeInputs,
) -> Result<Option<PendingScope>> {
    let cwd = cwd.to_path_buf();
    let mut pending = None;
    match cmd {
        // The first write publishes the scope once it succeeded. Reads use the
        // planned scope and never create a file. Commands that change the
        // store but start no project need an existing scope.
        CliCommand::Add {
            tenant_id,
            project_id,
            ..
        } => {
            let (resolved_tenant, resolved_project, plan) =
                resolve_for_write(&cwd, tenant_id.take(), project_id.take(), inputs)?;
            *tenant_id = Some(resolved_tenant);
            *project_id = resolved_project;
            pending = plan;
        }
        CliCommand::Experience {
            tenant_id,
            project_id,
            command,
            ..
        } => {
            let (tenant, project) = (tenant_id.take(), project_id.take());
            let (resolved_tenant, resolved_project) = if command.first_write() {
                let (tenant, project, plan) = resolve_for_write(&cwd, tenant, project, inputs)?;
                pending = plan;
                (tenant, project)
            } else if command.reads_only() {
                resolve_for_read(&cwd, tenant, project, inputs)?
            } else {
                resolve_required(&cwd, tenant, project)?
            };
            *tenant_id = Some(resolved_tenant);
            *project_id = resolved_project;
        }
        CliCommand::Search {
            tenant_id,
            project_id,
            ..
        }
        | CliCommand::AgentContext {
            tenant_id,
            project_id,
            ..
        }
        | CliCommand::ExportMarkdown {
            tenant_id,
            project_id,
            ..
        }
        | CliCommand::ExportOmf {
            tenant_id,
            project_id,
            ..
        } => {
            let (resolved_tenant, resolved_project) =
                resolve_for_read(&cwd, tenant_id.take(), project_id.take(), inputs)?;
            *tenant_id = Some(resolved_tenant);
            *project_id = resolved_project;
        }
        CliCommand::Get { tenant_id, .. }
        | CliCommand::Stats { tenant_id }
        | CliCommand::Export { tenant_id, .. } => {
            let (resolved_tenant, _) = resolve_for_read(&cwd, tenant_id.take(), None, inputs)?;
            *tenant_id = Some(resolved_tenant);
        }
        CliCommand::Delete { tenant_id, .. }
        | CliCommand::Outcome { tenant_id, .. }
        | CliCommand::ImportOmf { tenant_id, .. } => {
            let (resolved_tenant, _) = resolve_required(&cwd, tenant_id.take(), None)?;
            *tenant_id = Some(resolved_tenant);
        }
        CliCommand::Audit {
            tenant_id,
            project_id,
            ..
        }
        | CliCommand::Report {
            tenant_id,
            project_id,
            ..
        }
        | CliCommand::ConsolidateReview {
            tenant_id,
            project_id,
            ..
        } => {
            let (resolved_tenant, resolved_project) =
                resolve_optional(&cwd, tenant_id.take(), project_id.take())?;
            *tenant_id = resolved_tenant;
            *project_id = resolved_project;
        }
        _ => {}
    }
    Ok(pending)
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::cli::{CliQueryMode, ExperienceCommand, ExportFormat, SearchReranker, WarmMode};
    use crate::types::TenantId;

    /// A main checkout with a scope and a linked worktree next to it, laid out
    /// as `git worktree add ../wt` does, back-pointer included.
    pub(in crate::cli) fn sibling_worktree(root: &Path) -> (PathBuf, PathBuf) {
        let main = root.join("main-repo");
        let admin = main.join(".git/worktrees/wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let worktree = root.join("wt");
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
        write_scope_file(&main, "main_tenant", "main_project");
        (main, worktree)
    }

    pub(in crate::cli) fn write_scope_file(dir: &Path, tenant: &str, project: &str) {
        std::fs::create_dir_all(dir.join(".memd")).unwrap();
        std::fs::write(
            dir.join(".memd/project_scope.json"),
            format!(
                r#"{{"tenant_id":"{tenant}","project_id":"{project}","interface":"cli","cli_command":"memd","agent_context_output":".memd/context.md","project_dir":"."}}"#
            ),
        )
        .unwrap();
    }

    /// An owner rule for a test, which cannot change the owner of a file. The
    /// current user owns the paths below `root`, except the `foreign` entries,
    /// which another user owns. Everything above `root` (such as `/tmp`)
    /// belongs to someone else, so the test does not depend on the machine.
    pub(in crate::cli) fn owned_below(
        root: &Path,
        foreign: &[&Path],
    ) -> impl Fn(&Path) -> bool + Send + Sync + 'static {
        let root = root.to_path_buf();
        let foreign: Vec<PathBuf> = foreign.iter().map(|entry| entry.to_path_buf()).collect();
        move |path| path.starts_with(&root) && !foreign.iter().any(|entry| entry == path)
    }

    fn inputs(enabled: bool) -> super::super::session_start::AutoScopeInputs {
        super::super::session_start::AutoScopeInputs {
            default_tenant: "writer".to_string(),
            enabled,
            consolidate: false,
            owns: std::sync::Arc::new(owned_by_current_user),
            home: canonical_home(),
        }
    }

    fn inputs_with_owner(
        owns: impl Fn(&Path) -> bool + Send + Sync + 'static,
    ) -> super::super::session_start::AutoScopeInputs {
        super::super::session_start::AutoScopeInputs {
            owns: std::sync::Arc::new(owns),
            ..inputs(true)
        }
    }

    fn inputs_at(home: &Path) -> super::super::session_start::AutoScopeInputs {
        super::super::session_start::AutoScopeInputs {
            home: Some(home.to_path_buf()),
            ..inputs(true)
        }
    }

    fn unscoped_repository(root: &Path) -> (PathBuf, PathBuf) {
        let repo = root.join("My-Repo");
        let sub = repo.join("review/deep");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        (repo, sub)
    }

    fn shared_directory_with_a_git_entry(root: &Path) -> (PathBuf, PathBuf) {
        let shared = root.join("shared");
        let project = shared.join("My-Project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(shared.join(".git")).unwrap();
        (shared, project)
    }

    fn home_with_a_scope_and_a_loose_folder(root: &Path) -> (PathBuf, PathBuf) {
        let home = root.join("home");
        let folder = home.join("Downloads/My-Folder");
        std::fs::create_dir_all(&folder).unwrap();
        write_scope_file(&home, "home_tenant", "home_project");
        (home, folder)
    }

    fn add_command() -> CliCommand {
        CliCommand::Add {
            tenant_id: None,
            text: "Decision: the first write creates the scope. Agent action: none.".to_string(),
            chunk_type: crate::types::ChunkType::Decision,
            project_id: None,
            tags: None,
            source_uri: None,
            source_path: None,
            warm: WarmMode::Off,
        }
    }

    fn search_command() -> CliCommand {
        CliCommand::Search {
            tenant_id: None,
            query: Some("scope fallback".to_string()),
            query_positional: None,
            k: 2,
            project_id: None,
            task_id: None,
            thread_id: None,
            compact: false,
            dedupe_by_source: false,
            token_budget: None,
            mode: CliQueryMode::Generic,
            no_text: false,
            include_artifact: false,
            include_superseded: false,
            format: ExportFormat::Json,
            output: None,
            reranker: SearchReranker::None,
            reranker_model: "model".to_string(),
            reranker_device: "cpu".to_string(),
            reranker_batch_size: 1,
            reranker_timeout_seconds: 1,
            reranker_python: "python3".to_string(),
            warm: WarmMode::Off,
        }
    }

    fn experience_command(command: ExperienceCommand) -> CliCommand {
        CliCommand::Experience {
            tenant_id: None,
            project_id: None,
            output: None,
            warm: WarmMode::Off,
            command,
        }
    }

    fn resolved_ids(command: CliCommand) -> (Option<String>, Option<String>) {
        match command {
            CliCommand::Search {
                tenant_id,
                project_id,
                ..
            } => (tenant_id, project_id),
            CliCommand::Stats { tenant_id } => (tenant_id, None),
            _ => panic!("unexpected command"),
        }
    }

    fn resolved(
        folder: &Path,
        mut command: CliCommand,
        inputs: &super::super::session_start::AutoScopeInputs,
    ) -> ((Option<String>, Option<String>), Option<PendingScope>) {
        let pending = resolve_command_scope_at(folder, &mut command, inputs).unwrap();
        let ids = match command {
            CliCommand::Add {
                tenant_id,
                project_id,
                ..
            }
            | CliCommand::Experience {
                tenant_id,
                project_id,
                ..
            } => (tenant_id, project_id),
            other => resolved_ids(other),
        };
        (ids, pending)
    }

    fn ids(tenant: &str, project: &str) -> (Option<String>, Option<String>) {
        (Some(tenant.to_string()), Some(project.to_string()))
    }

    #[test]
    fn resolve_required_fallback_explicit_override_and_missing_message() {
        // Without a scope file, resolve_required returns the exact diagnostic message.
        let empty = tempfile::tempdir().unwrap();
        let err = resolve_required(empty.path(), None, None).unwrap_err();
        let MemdError::ValidationError(message) = err else {
            panic!("unexpected error variant");
        };
        assert_eq!(
            message,
            format!(
                "no --tenant-id given and no .memd/project_scope.json found upward from {}; this command needs an existing scope: the first `memd add` creates it, or pass --tenant-id",
                empty.path().display()
            )
        );

        // With a scope file, missing flags inherit tenant+project, but explicit tenant
        // must NOT borrow the file's project_id (cross-project footgun guard).
        let dir = tempfile::tempdir().unwrap();
        write_scope_file(dir.path(), "scoped_tenant", "scoped_project");
        let (tenant_id, project_id) = match search_command() {
            CliCommand::Search {
                tenant_id,
                project_id,
                ..
            } => resolve_required(dir.path(), tenant_id, project_id).unwrap(),
            _ => panic!("unexpected command"),
        };
        assert_eq!(tenant_id, "scoped_tenant");
        assert_eq!(project_id.as_deref(), Some("scoped_project"));

        let (explicit_tenant, explicit_project) =
            resolve_required(dir.path(), Some("other_tenant".to_string()), None).unwrap();
        assert_eq!(explicit_tenant, "other_tenant");
        assert_eq!(explicit_project, None);
    }

    #[test]
    fn malformed_and_unreadable_scope_fail_closed_unless_explicit() {
        // 1. Malformed child scope errors instead of walking up to parent; explicit bypasses it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".memd")).unwrap();
        std::fs::write(
            dir.path().join(".memd/project_scope.json"),
            r#"{"tenant_id": "parent_tenant"}"#,
        )
        .unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir_all(child.join(".memd")).unwrap();
        std::fs::write(child.join(".memd/project_scope.json"), "{ not json").unwrap();

        let err = resolve_required(&child, None, None).unwrap_err();
        let MemdError::ValidationError(message) = err else {
            panic!("unexpected error variant");
        };
        assert!(
            message.contains("malformed") && message.contains("memd init"),
            "unexpected message: {message}"
        );
        assert_eq!(
            resolve_required(&child, Some("explicit_tenant".to_string()), None)
                .unwrap()
                .0,
            "explicit_tenant"
        );

        // 2. Cached operation-scope error keeps exactly one validation prefix; explicit bypasses it.
        let mut cache = OperationScopeCache::default();
        let first =
            apply_operation_scope_at(&child, serde_json::json!({"text": "first"}), &mut cache)
                .unwrap_err()
                .to_string();
        let replay =
            apply_operation_scope_at(&child, serde_json::json!({"text": "second"}), &mut cache)
                .unwrap_err()
                .to_string();
        assert_eq!(replay, first);
        assert_eq!(replay.matches("validation error:").count(), 1, "{replay}");

        let mut bypass_cache = OperationScopeCache::default();
        let explicit = apply_operation_scope_at(
            &child,
            serde_json::json!({"tenant_id": "explicit_tenant"}),
            &mut bypass_cache,
        )
        .unwrap();
        assert_eq!(explicit["tenant_id"], "explicit_tenant");

        // 3. Unreadable scope path (directory where file expected) fails closed without walk-up.
        let unreadable = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(unreadable.path().join(".memd/project_scope.json")).unwrap();
        let sub = unreadable.path().join("child");
        std::fs::create_dir_all(&sub).unwrap();
        let mut err_cache = OperationScopeCache::default();
        let error = apply_operation_scope_at(
            &sub,
            serde_json::json!({"text": "do not route"}),
            &mut err_cache,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unable to read"), "{error}");
        assert!(
            error.to_string().contains(".memd/project_scope.json"),
            "{error}"
        );

        let mut ok_cache = OperationScopeCache::default();
        let explicit = apply_operation_scope_at(
            &sub,
            serde_json::json!({"tenant_id": "explicit_tenant"}),
            &mut ok_cache,
        )
        .unwrap();
        assert_eq!(explicit["tenant_id"], "explicit_tenant");
    }

    #[test]
    fn operation_arguments_inherit_scope_without_overriding_explicit_values() {
        let dir = tempfile::tempdir().unwrap();
        write_scope_file(dir.path(), "scoped_tenant", "scoped_project");

        let cases = [
            (
                serde_json::json!({"text": "scope me"}),
                "scoped_tenant",
                Some("scoped_project"),
            ),
            (
                serde_json::json!({"project_id": "override"}),
                "scoped_tenant",
                Some("override"),
            ),
            (
                serde_json::json!({"tenant_id": "other_tenant"}),
                "other_tenant",
                None,
            ),
            (
                serde_json::json!({"tenant_id": null}),
                "scoped_tenant",
                Some("scoped_project"),
            ),
        ];
        for (input, want_tenant, want_project) in cases {
            let mut cache = OperationScopeCache::default();
            let got = apply_operation_scope_at(dir.path(), input, &mut cache).unwrap();
            assert_eq!(got["tenant_id"], want_tenant);
            assert_eq!(got.get("project_id").and_then(|v| v.as_str()), want_project);
        }
    }

    #[test]
    fn linked_worktree_scope_inheritance_override_and_malformed_main() {
        let dir = tempfile::tempdir().unwrap();
        let (main, worktree) = sibling_worktree(dir.path());
        let sub = worktree.join("src/deep");
        std::fs::create_dir_all(&sub).unwrap();

        // Worktree root and subdir inherit main checkout scope.
        for start in [&worktree, &sub] {
            let (tenant, project) = resolve_required(start, None, None).unwrap();
            assert_eq!(tenant, "main_tenant");
            assert_eq!(project.as_deref(), Some("main_project"));
        }

        // Worktree's own scope file overrides main checkout.
        write_scope_file(&worktree, "wt_tenant", "wt_project");
        assert_eq!(
            resolve_required(&worktree, None, None).unwrap().0,
            "wt_tenant"
        );

        // Malformed main checkout scope stops the walk when worktree has no own scope.
        std::fs::remove_dir_all(worktree.join(".memd")).unwrap();
        std::fs::write(main.join(".memd/project_scope.json"), b"{not json").unwrap();
        let error = resolve_required(&worktree, None, None).unwrap_err();
        assert!(error.to_string().contains("malformed"), "{error}");
    }

    #[test]
    fn worktree_security_independent_clone_forged_pointers_and_symlinked_dot_git() {
        let dir = tempfile::tempdir().unwrap();
        let (main, worktree) = sibling_worktree(dir.path());
        assert!(main_checkout_of_linked_worktree(&worktree).is_some());

        // 1. Independent clone does not inherit main checkout scope.
        let clone = dir.path().join("clone");
        std::fs::create_dir_all(clone.join(".git")).unwrap();
        assert!(resolve_required(&clone, None, None).is_err());

        // 2. Forged `.git` pointing at victim's worktree admin is refused.
        let forged = dir.path().join("forged");
        std::fs::create_dir_all(&forged).unwrap();
        std::fs::write(
            forged.join(".git"),
            format!("gitdir: {}/.git/worktrees/wt\n", main.display()),
        )
        .unwrap();
        assert_eq!(main_checkout_of_linked_worktree(&forged), None);
        assert!(resolve_required(&forged, None, None).is_err());

        // 3. Attacker-owned admin dir outside victim repo with matching back-pointer is refused.
        let attacker = dir.path().join("attacker");
        let admin = dir.path().join("attacker-admin");
        std::fs::create_dir_all(&attacker).unwrap();
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(
            admin.join("commondir"),
            format!("{}\n", main.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}/.git\n", attacker.display()),
        )
        .unwrap();
        std::fs::write(
            attacker.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        assert_eq!(main_checkout_of_linked_worktree(&attacker), None);
        assert!(resolve_required(&attacker, None, None).is_err());

        // 4. Symlinked `.git` file is refused.
        let link_dir = dir.path().join("link-wt");
        std::fs::create_dir_all(&link_dir).unwrap();
        std::os::unix::fs::symlink(worktree.join(".git"), link_dir.join(".git")).unwrap();
        assert_eq!(main_checkout_of_linked_worktree(&link_dir), None);
    }

    #[test]
    fn scope_walk_boundaries_home_nested_clone_worktree_and_symlink() {
        // 1. Repo below home does not inherit home scope; non-repo plain dir does; repo's own scope wins.
        let home_tmp = tempfile::tempdir().unwrap();
        let home = home_tmp.path().canonicalize().unwrap();
        write_scope_file(&home, "home_tenant", "home_project");
        let repo = home.join("repo");
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let plain = home.join("notes/deep");
        std::fs::create_dir_all(&plain).unwrap();

        assert!(
            find_project_scope_with_home(&sub, Some(&home), &owned_by_current_user)
                .unwrap()
                .is_none()
        );
        assert!(
            find_project_scope_with_home(&repo, Some(&home), &owned_by_current_user)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            find_project_scope_with_home(&plain, Some(&home), &owned_by_current_user)
                .unwrap()
                .unwrap()
                .tenant_id,
            "home_tenant"
        );
        write_scope_file(&repo, "repo_tenant", "repo_project");
        assert_eq!(
            find_project_scope_with_home(&sub, Some(&home), &owned_by_current_user)
                .unwrap()
                .unwrap()
                .tenant_id,
            "repo_tenant"
        );

        // 2. Nested clone and unscoped linked worktree stop walk at their own boundaries.
        let boundary_tmp = tempfile::tempdir().unwrap();
        let root = boundary_tmp.path().canonicalize().unwrap();
        write_scope_file(&root, "outer_tenant", "outer");
        let clone = root.join("outer-dir/clone");
        std::fs::create_dir_all(clone.join(".git")).unwrap();
        std::fs::create_dir_all(clone.join("sub")).unwrap();
        assert!(
            find_project_scope_with_home(&clone.join("sub"), None, &owned_by_current_user)
                .unwrap()
                .is_none()
        );
        assert!(
            find_project_scope_with_home(&clone, None, &owned_by_current_user)
                .unwrap()
                .is_none()
        );

        let (main, worktree) = sibling_worktree(&root.join("wt-parent"));
        std::fs::remove_file(main.join(".memd/project_scope.json")).unwrap();
        std::fs::create_dir_all(worktree.join("sub")).unwrap();
        assert!(
            find_project_scope_with_home(&worktree.join("sub"), None, &owned_by_current_user)
                .unwrap()
                .is_none()
        );

        // 3. Symlink + `..` is resolved before the walk (`/a/link/../src` -> `/b/repo/src`).
        let sym_tmp = tempfile::tempdir().unwrap();
        let sym_root = sym_tmp.path().canonicalize().unwrap();
        let b_repo = sym_root.join("b/repo");
        std::fs::create_dir_all(b_repo.join(".git")).unwrap();
        std::fs::create_dir_all(b_repo.join("sub")).unwrap();
        std::fs::create_dir_all(b_repo.join("src")).unwrap();
        write_scope_file(&b_repo, "repo_tenant", "repo_project");
        std::fs::create_dir_all(sym_root.join("a")).unwrap();
        std::os::unix::fs::symlink(b_repo.join("sub"), sym_root.join("a/link")).unwrap();
        assert_eq!(
            find_project_scope_with_home(
                &sym_root.join("a/link/../src"),
                None,
                &owned_by_current_user,
            )
            .unwrap()
            .unwrap()
            .tenant_id,
            "repo_tenant"
        );
    }

    #[tokio::test]
    async fn flagless_add_plans_stores_publishes_and_reuses_scope() {
        use crate::cli::write_commands::{cli_add_rendered, CliAddRenderOptions};
        use crate::store::{MemoryStore, Store};

        let dir = tempfile::tempdir().unwrap();
        let (repo, sub) = unscoped_repository(dir.path());
        let mut command = add_command();

        let pending = resolve_command_scope_at(&sub, &mut command, &inputs(true))
            .unwrap()
            .expect("a flagless first write plans a scope");
        let CliCommand::Add {
            tenant_id,
            project_id,
            text,
            chunk_type,
            ..
        } = command
        else {
            panic!("unexpected command");
        };
        assert_eq!(tenant_id.as_deref(), Some("writer"));
        assert_eq!(project_id.as_deref(), Some("my_repo"));
        assert!(!repo.join(".memd").exists());
        assert!(!sub.join(".memd").exists());

        let store = MemoryStore::new();
        cli_add_rendered(
            &store,
            None,
            CliAddRenderOptions {
                tenant_id: tenant_id.unwrap(),
                text,
                chunk_type,
                project_id: project_id.clone(),
                tags: None,
                source_uri: None,
                source_path: None,
            },
        )
        .await
        .unwrap();
        let stored = store
            .list_chunks_for_project(
                &TenantId::new("writer").unwrap(),
                project_id.as_deref(),
                5,
                0,
            )
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert!(!repo.join(".memd").exists());

        assert!(pending.publish().unwrap());
        assert!(repo.join(".memd/project_scope.json").exists());
        assert!(!sub.join(".memd").exists());
        assert!(!repo.join("review/.memd").exists());

        let mut again = add_command();
        assert!(resolve_command_scope_at(&sub, &mut again, &inputs(true))
            .unwrap()
            .is_none());
    }

    #[test]
    fn unpublished_plan_concurrent_writes_and_explicit_tenant_add() {
        // 1. Dropped unpublished plan leaves nothing on disk.
        let dir = tempfile::tempdir().unwrap();
        let (repo, sub) = unscoped_repository(dir.path());
        let mut cmd = add_command();
        drop(resolve_command_scope_at(&sub, &mut cmd, &inputs(true)).unwrap());
        assert_eq!(std::fs::read_dir(&repo).unwrap().count(), 2);
        assert!(!repo.join(".memd").exists());

        // 2. Explicit tenant add creates no scope plan.
        let mut explicit = add_command();
        if let CliCommand::Add { tenant_id, .. } = &mut explicit {
            *tenant_id = Some("explicit".to_string());
        }
        assert!(resolve_command_scope_at(&sub, &mut explicit, &inputs(true))
            .unwrap()
            .is_none());
        assert!(!repo.join(".memd").exists());

        // 3. Two concurrent first writes publish a single scope file (first wins).
        let mut first = add_command();
        let mut second = add_command();
        let other = super::super::session_start::AutoScopeInputs {
            default_tenant: "other".to_string(),
            ..inputs(true)
        };
        let first_plan = resolve_command_scope_at(&sub, &mut first, &inputs(true))
            .unwrap()
            .unwrap();
        let second_plan = resolve_command_scope_at(&sub, &mut second, &other)
            .unwrap()
            .unwrap();
        assert!(first_plan.publish().unwrap());
        assert!(!second_plan.publish().unwrap(), "the loser adopts the file");
        let names: Vec<_> = std::fs::read_dir(repo.join(".memd"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["project_scope.json"]);
        let text = std::fs::read_to_string(repo.join(".memd/project_scope.json")).unwrap();
        assert!(text.contains("\"writer\""), "{text}");
    }

    #[test]
    fn flagless_reads_mutations_and_worktree_planning_parity() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, sub) = unscoped_repository(dir.path());

        // Search and tenant-only Stats use planned scope without creating `.memd`.
        let mut search = search_command();
        assert!(resolve_command_scope_at(&sub, &mut search, &inputs(true))
            .unwrap()
            .is_none());
        assert_eq!(resolved_ids(search), ids("writer", "my_repo"));

        let mut stats = CliCommand::Stats { tenant_id: None };
        resolve_command_scope_at(&sub, &mut stats, &inputs(true)).unwrap();
        assert_eq!(resolved_ids(stats).0.as_deref(), Some("writer"));
        assert!(!repo.join(".memd").exists());
        assert!(!sub.join(".memd").exists());

        // Mutating Delete requires an existing scope.
        let mut delete = CliCommand::Delete {
            tenant_id: None,
            chunk_id: "0".to_string(),
            warm: WarmMode::Off,
        };
        let msg = resolve_command_scope_at(&sub, &mut delete, &inputs(true))
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("needs an existing scope") && msg.contains("--tenant-id"),
            "{msg}"
        );
        assert!(!repo.join(".memd").exists());

        // Main root, main subdir, linked worktree, and worktree subdir plan identical IDs.
        let wt_tmp = tempfile::tempdir().unwrap();
        let wt_root = wt_tmp.path().canonicalize().unwrap();
        let (main, worktree) = sibling_worktree(&wt_root);
        std::fs::remove_dir_all(main.join(".memd")).unwrap();
        let main_sub = main.join("review/deep");
        let wt_sub = worktree.join("src");
        std::fs::create_dir_all(&main_sub).unwrap();
        std::fs::create_dir_all(&wt_sub).unwrap();

        for start in [&main, &main_sub, &worktree, &wt_sub] {
            let mut cmd = search_command();
            resolve_command_scope_at(start, &mut cmd, &inputs(true)).unwrap();
            assert_eq!(resolved_ids(cmd), ids("writer", "main_repo"));
        }
        assert!(!main.join(".memd").exists());
        assert!(!worktree.join(".memd").exists());
    }

    #[test]
    fn skip_marker_and_disabled_auto_scope_block_reads_and_adds() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, sub) = unscoped_repository(dir.path());

        let mut disabled_search = search_command();
        let msg = resolve_command_scope_at(&sub, &mut disabled_search, &inputs(false))
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("MEMD_AUTO_SCOPE=0") && msg.contains("--tenant-id"),
            "{msg}"
        );
        let mut disabled_add = add_command();
        assert!(resolve_command_scope_at(&sub, &mut disabled_add, &inputs(false)).is_err());
        assert!(!repo.join(".memd").exists());

        std::fs::write(repo.join(".memd-skip"), "").unwrap();
        let mut skipped_search = search_command();
        let msg = resolve_command_scope_at(&sub, &mut skipped_search, &inputs(true))
            .unwrap_err()
            .to_string();
        assert!(msg.contains(".memd-skip"), "{msg}");
        let mut skipped_add = add_command();
        assert!(resolve_command_scope_at(&sub, &mut skipped_add, &inputs(true)).is_err());
        assert!(!repo.join(".memd/project_scope.json").exists());
        assert!(!sub.join(".memd").exists());
    }

    #[test]
    fn owner_rule_accepts_current_user_entries_and_rejects_root() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        assert!(owned_by_current_user(dir.path()));
        assert!(owned_by_current_user(&file));
        assert!(owned_by_current_user(&link));
        assert!(!owned_by_current_user(&dir.path().join("missing")));
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            assert!(!owned_by_current_user(Path::new("/")));
        }
    }

    #[test]
    fn foreign_git_entry_ignored_for_repo_boundary_and_fallback_walk() {
        // 1. Foreign `.git` or foreign shared dir is not a repository root; project plans own scope.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (shared, project) = shared_directory_with_a_git_entry(&root);

        assert_eq!(
            enclosing_repository(&project, Some(&root), &owned_by_current_user)
                .unwrap()
                .repo_root,
            shared
        );
        for foreign in [shared.join(".git"), shared.clone()] {
            let owns = owned_below(&root, &[&foreign]);
            assert!(
                enclosing_repository(&project, Some(&root), &owns).is_none(),
                "{} belongs to another user",
                foreign.display()
            );
        }

        let mut owned_cmd = add_command();
        let owned_pending = resolve_command_scope_at(
            &project,
            &mut owned_cmd,
            &inputs_with_owner(owned_below(&root, &[])),
        )
        .unwrap()
        .unwrap();
        assert_eq!(owned_pending.scope_dir(), shared);

        let mut foreign_cmd = add_command();
        let foreign_pending = resolve_command_scope_at(
            &project,
            &mut foreign_cmd,
            &inputs_with_owner(owned_below(&root, &[&shared.join(".git")])),
        )
        .unwrap()
        .unwrap();
        assert_eq!(foreign_pending.scope_dir(), project);
        let CliCommand::Add {
            tenant_id,
            project_id,
            ..
        } = foreign_cmd
        else {
            panic!("unexpected command");
        };
        assert_eq!(tenant_id.as_deref(), Some("writer"));
        assert_eq!(project_id.as_deref(), Some("my_project"));
        assert!(foreign_pending.publish().unwrap());
        assert!(project.join(".memd/project_scope.json").exists());
        assert!(!shared.join(".memd").exists());

        // 2. Foreign inner `.git` is skipped in favor of owned outer repository.
        let nested = tempfile::tempdir().unwrap();
        let nroot = nested.path().canonicalize().unwrap();
        let outer = nroot.join("outer");
        let inner = outer.join("inner");
        let leaf = inner.join("project");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        std::fs::create_dir_all(inner.join(".git")).unwrap();
        write_scope_file(&outer, "outer_tenant", "outer_project");

        assert_eq!(
            enclosing_repository(&leaf, Some(&nroot), &owned_by_current_user)
                .unwrap()
                .repo_root,
            inner
        );
        assert!(
            find_project_scope_with_home(&leaf, Some(&nroot), &owned_by_current_user)
                .unwrap()
                .is_none()
        );
        let owns = owned_below(&nroot, &[&inner.join(".git")]);
        assert_eq!(
            enclosing_repository(&leaf, Some(&nroot), &owns)
                .unwrap()
                .repo_root,
            outer
        );
        assert_eq!(
            find_project_scope_with_home(&leaf, Some(&nroot), &owns)
                .unwrap()
                .unwrap()
                .tenant_id,
            "outer_tenant"
        );
    }

    #[test]
    fn foreign_worktree_or_main_checkout_rejected_by_enclosing_and_trusted_checks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (main, worktree) = sibling_worktree(&root);

        assert_eq!(
            enclosing_repository(&worktree, Some(&root), &owned_by_current_user)
                .unwrap()
                .main_checkout,
            Some(main.clone())
        );
        assert_eq!(
            trusted_main_checkout(&worktree, &owned_by_current_user),
            Some(main.clone())
        );
        assert_eq!(
            find_project_scope_with_home(&worktree, Some(&root), &owned_by_current_user)
                .unwrap()
                .unwrap()
                .tenant_id,
            "main_tenant"
        );

        // Foreign main checkout, foreign main/.git, or foreign worktree/.git all reject the link.
        for foreign in [main.clone(), main.join(".git"), worktree.join(".git")] {
            let owns = owned_below(&root, &[&foreign]);
            assert!(
                enclosing_repository(&worktree, Some(&root), &owns).is_none(),
                "{} belongs to another user",
                foreign.display()
            );
            assert_eq!(trusted_main_checkout(&worktree, &owns), None);
            assert!(find_project_scope_with_home(&worktree, Some(&root), &owns)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn rejected_worktree_pointer_does_not_choose_the_project_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (main, worktree) = sibling_worktree(&root);
        std::fs::remove_dir_all(main.join(".memd")).unwrap();

        let mut command = add_command();
        let owner = inputs_with_owner(owned_below(&root, &[&main.join(".git")]));
        let pending = resolve_command_scope_at(&worktree, &mut command, &owner)
            .unwrap()
            .expect("a flagless first write plans a scope");
        let CliCommand::Add { project_id, .. } = command else {
            panic!("unexpected command");
        };
        assert_eq!(project_id.as_deref(), Some("wt"));
        assert_eq!(pending.scope_dir(), worktree);
    }

    #[test]
    fn foreign_scope_file_unreadable_memd_and_unowned_dir_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let shared = root.join("shared");
        let project = shared.join("project");
        std::fs::create_dir_all(&project).unwrap();
        write_scope_file(&shared, "shared_tenant", "shared_project");
        let file = shared.join(".memd/project_scope.json");
        let memd = shared.join(".memd");

        // Owned scope file is found.
        match locate_project_scope_with_home(&project, Some(&root), &owned_by_current_user) {
            Ok(LocatedScope::Found { path, scope }) => {
                assert_eq!(path, file);
                assert_eq!(scope.tenant_id, "shared_tenant");
            }
            other => panic!("unexpected result: {other:?}"),
        }

        // Foreign file or `.memd` dir (even mode 000) is reported as Missing { not_owned } without error.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        for foreign in [file.clone(), memd.clone()] {
            let owns = owned_below(&root, &[&foreign]);
            let located = locate_project_scope_with_home(&project, Some(&root), &owns);
            let Ok(LocatedScope::Missing { not_owned }) = located else {
                panic!("{} belongs to another user: {located:?}", foreign.display());
            };
            assert_eq!(not_owned, [foreign]);
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        std::fs::set_permissions(&memd, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable_memd =
            find_project_scope_with_home(&project, Some(&root), &owned_below(&root, &[&memd]));
        std::fs::set_permissions(&memd, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unreadable_memd.unwrap().is_none());

        // Walk continues past ignored foreign file to owned ancestor scope.
        write_scope_file(&root, "own_tenant", "own_project");
        assert_eq!(
            find_project_scope_with_home(&project, Some(&root), &owned_below(&root, &[&file]))
                .unwrap()
                .unwrap()
                .tenant_id,
            "own_tenant"
        );

        // Flagless add/search in unowned dir fail with clear message and write nothing.
        let unowned = tempfile::tempdir().unwrap();
        let unowned_proj = unowned.path().join("project");
        std::fs::create_dir_all(&unowned_proj).unwrap();
        let nothing_owned = inputs_with_owner(|_| false);
        for mut command in [add_command(), search_command()] {
            let message = resolve_command_scope_at(&unowned_proj, &mut command, &nothing_owned)
                .unwrap_err()
                .to_string();
            assert!(
                message.contains("the directory belongs to another user")
                    && message.contains("--tenant-id"),
                "{message}"
            );
        }
        assert!(!unowned_proj.join(".memd").exists());
    }

    #[test]
    fn foreign_parent_directory_and_symlinked_scope_or_memd_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();

        // 1. Symlinked scope file and symlinked `.memd` directory are ignored as untrusted.
        write_scope_file(&root.join("elsewhere"), "linked", "linked_project");
        let with_file_link = root.join("with-file-link");
        std::fs::create_dir_all(with_file_link.join(".memd")).unwrap();
        let file_link = with_file_link.join(".memd/project_scope.json");
        std::os::unix::fs::symlink(root.join("elsewhere/.memd/project_scope.json"), &file_link)
            .unwrap();
        let with_dir_link = root.join("with-dir-link");
        std::fs::create_dir_all(&with_dir_link).unwrap();
        let dir_link = with_dir_link.join(".memd");
        std::os::unix::fs::symlink(root.join("elsewhere/.memd"), &dir_link).unwrap();

        for (project, ignored) in [(with_file_link, file_link), (with_dir_link, dir_link)] {
            let located =
                locate_project_scope_with_home(&project, Some(&root), &owned_by_current_user);
            let Ok(LocatedScope::Missing { not_owned }) = located else {
                panic!("{} is a symlink: {located:?}", ignored.display());
            };
            assert_eq!(not_owned, [ignored]);
        }

        // 2. Scope inside a foreign parent directory is ignored (owner could rename `.memd`).
        let shared = root.join("shared");
        let project = shared.join("project");
        std::fs::create_dir_all(&project).unwrap();
        write_scope_file(&shared, "shared_tenant", "shared_project");
        let owns = owned_below(&root, &[&shared]);
        let Ok(LocatedScope::Missing { not_owned }) =
            locate_project_scope_with_home(&project, Some(&root), &owns)
        else {
            panic!("expected Missing for foreign parent dir");
        };
        assert_eq!(not_owned, [shared.join(".memd")]);
        assert!(foreign_scope_entry(&project, "project_scope.json", &owns).is_none());

        // 3. Owned symlink to a foreign directory does not make its scope trusted.
        let foreign = root.join("foreign");
        std::fs::create_dir_all(&foreign).unwrap();
        write_scope_file(&foreign, "chosen_by_other", "p");
        let link = root.join("link");
        std::os::unix::fs::symlink(&foreign, &link).unwrap();
        assert!(foreign_scope_entry(
            &link,
            "project_scope.json",
            &owned_below(&root, &[&foreign])
        )
        .is_some());
    }

    #[test]
    fn loose_folder_below_home_first_writes_plan_own_scope() {
        let dir = tempfile::tempdir().unwrap();
        let (home, folder) =
            home_with_a_scope_and_a_loose_folder(&dir.path().canonicalize().unwrap());
        let home_scope = std::fs::read(home.join(".memd/project_scope.json")).unwrap();

        let record = ExperienceCommand::Record {
            json: Some("{}".to_string()),
            input: None,
        };
        let note = ExperienceCommand::Note {
            file: PathBuf::from("case.json"),
            emit: false,
            event_id: None,
            shared_id: None,
            compact: false,
            jsonl: false,
        };
        for command in [
            add_command(),
            experience_command(record),
            experience_command(note),
        ] {
            let (got, pending) = resolved(&folder, command, &inputs_at(&home));
            assert_eq!(got, ids("writer", "my_folder"));
            assert_eq!(pending.expect("plans folder scope").scope_dir(), folder);
        }

        let (_, pending) = resolved(&folder, add_command(), &inputs_at(&home));
        assert!(pending.unwrap().publish().unwrap());
        let published = std::fs::read_to_string(folder.join(".memd/project_scope.json")).unwrap();
        assert!(published.contains("\"my_folder\""), "{published}");
        assert_eq!(
            std::fs::read(home.join(".memd/project_scope.json")).unwrap(),
            home_scope
        );

        let (got, pending) = resolved(&folder, add_command(), &inputs_at(&home));
        assert_eq!(got, ids("writer", "my_folder"));
        assert!(pending.is_none());
    }

    #[test]
    fn loose_folder_reads_home_and_intermediate_scope_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (home, folder) = home_with_a_scope_and_a_loose_folder(&root);

        // 1. Flagless reads in loose folder below home use home scope and create nothing.
        let find = ExperienceCommand::Find {
            query: "lesson".to_string(),
            machine: None,
            tool: None,
            version: None,
            project_only: false,
            limit: 5,
            strict: false,
            include_retired: false,
            exclude_failing: false,
            human: false,
        };
        let get = ExperienceCommand::Get {
            problem_id: "problem".to_string(),
        };
        for command in [
            search_command(),
            experience_command(find),
            experience_command(get),
        ] {
            let (got, pending) = resolved(&folder, command, &inputs_at(&home));
            assert_eq!(got, ids("home_tenant", "home_project"));
            assert!(pending.is_none());
        }
        let (got, _) = resolved(
            &folder,
            CliCommand::Stats { tenant_id: None },
            &inputs_at(&home),
        );
        assert_eq!(got, (Some("home_tenant".to_string()), None));
        assert!(!folder.join(".memd").exists());

        // 2. Home folder itself uses its scope for both add and search.
        for command in [add_command(), search_command()] {
            let (got, pending) = resolved(&home, command, &inputs_at(&home));
            assert_eq!(got, ids("home_tenant", "home_project"));
            assert!(pending.is_none());
        }

        // 3. Intermediate scope between folder and home applies to both add and search.
        write_scope_file(&home.join("Downloads"), "mid_tenant", "mid_project");
        for command in [add_command(), search_command()] {
            let (got, pending) = resolved(&folder, command, &inputs_at(&home));
            assert_eq!(got, ids("mid_tenant", "mid_project"));
            assert!(pending.is_none());
        }
    }

    #[test]
    fn repository_below_home_plans_its_own_scope_regardless_of_home_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (home, _folder) = home_with_a_scope_and_a_loose_folder(&root);
        let (repo, sub) = unscoped_repository(&home);

        for command in [add_command(), search_command()] {
            let (got, _) = resolved(&sub, command, &inputs_at(&home));
            assert_eq!(got, ids("writer", "my_repo"));
        }
        assert!(!repo.join(".memd").exists());
    }
}
