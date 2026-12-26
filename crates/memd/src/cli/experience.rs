//! Client-side experience commands. Verification commands never run in the worker.

use std::io::Read;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use serde::Deserialize;
use serde_json::{json, Value};

use super::CliCommand;
use crate::error::{MemdError, Result};
use crate::experience::{
    self, CaseFile, CheckReceipt, ExperienceBundleV1, ExperienceContext, ExperienceOutcomeKind,
    LessonQuery, RecordEvent, ReflectQuery,
};
use crate::store::Store;
use crate::types::{ProjectId, TenantId};

/// Record, retrieve, verify, and transfer operational experience.
#[derive(Debug, Clone, Subcommand)]
pub enum ExperienceCommand {
    /// Record a problem, attempt, conditional lesson, or correction from JSON.
    Record {
        /// JSON object containing an `event` and optional observation time.
        #[arg(long, conflicts_with = "input", required_unless_present = "input")]
        json: Option<String>,
        /// File containing the event JSON object.
        #[arg(long)]
        input: Option<PathBuf>,
    },
    /// Record a solved problem from a case file: problem, attempts, check, lesson.
    ///
    /// The file holds the case JSON, or `-` for stdin. A check the agent only
    /// observed is stored as such and the lesson reads `evidence: observed`.
    Note {
        file: PathBuf,
        /// Validate the file and print the canonical case JSON. Opens no store
        /// and needs no tenant or project.
        #[arg(long)]
        emit: bool,
        /// Retry a single submission with the same project-scoped ID.
        #[arg(long, conflicts_with_all = ["emit", "jsonl"])]
        event_id: Option<String>,
        /// ID of the same case in an external exchange. Stored as provenance;
        /// a second note with the same ID returns the stored case.
        #[arg(long)]
        shared_id: Option<String>,
        /// Store the full case, but create a searchable row only for the
        /// lesson.
        #[arg(long)]
        compact: bool,
        /// Read JSON Lines: each line is a case, or an envelope with `case`
        /// and optional `shared_id`, `project`, `outcomes` and `retired`.
        /// All lines are stored in one run and a JSON summary is printed.
        #[arg(long, conflicts_with_all = ["emit", "shared_id"])]
        jsonl: bool,
    },
    /// Replace the current lessons of an active problem with a checked fix.
    Evolve {
        problem_id: String,
        /// Retry this evolution with the same ID, even after later edits.
        #[arg(long)]
        event_id: Option<String>,
        /// Case JSON file in the same format as note, or `-` for stdin.
        file: PathBuf,
        /// Only index the replacement lesson for search.
        #[arg(long)]
        compact: bool,
        /// External case ID to store as provenance.
        #[arg(long)]
        shared_id: Option<String>,
    },
    /// Read a problem and its attempts, checks, and current lessons.
    ///
    /// A case from another project is readable when it has a shared lesson.
    Get { problem_id: String },
    /// Find current lessons that share words with an error description.
    ///
    /// Search relevance and recorded reuse outcomes rank the matches.
    ///
    /// Lessons that other projects share are included unless `--project-only`.
    /// A lesson for another `--machine`, `--tool` or `--version` is left out.
    /// A condition you do not pass is listed in `unverified_conditions`.
    Find {
        query: String,
        /// Keep only lessons for this machine or for any machine. Without it,
        /// the calling machine breaks ranking ties unless strict filtering applies.
        #[arg(long)]
        machine: Option<String>,
        #[arg(long)]
        tool: Option<String>,
        #[arg(long)]
        version: Option<String>,
        /// Consider only lessons recorded in this project.
        #[arg(long)]
        project_only: bool,
        #[arg(short, long, default_value_t = 5)]
        limit: usize,
        /// Abstain when a lesson states a condition that you did not pass.
        /// The calling machine then stands in for `--machine`.
        #[arg(long)]
        strict: bool,
        /// Also return lessons of retired cases.
        #[arg(long)]
        include_retired: bool,
        /// Hide cases where twice the failure count exceeds the success count.
        #[arg(long)]
        exclude_failing: bool,
        /// Print a short text list instead of JSON.
        #[arg(long)]
        human: bool,
    },
    /// Record how one reuse of a case went.
    #[command(group(clap::ArgGroup::new("result").required(true)))]
    Outcome {
        problem_id: String,
        /// The lesson solved the problem.
        #[arg(long, group = "result")]
        helped: bool,
        /// The lesson was applied and did not solve the problem.
        #[arg(long, group = "result")]
        failed: bool,
        /// The lesson did not fit the situation.
        #[arg(long, group = "result")]
        not_applicable: bool,
        #[arg(long)]
        note: Option<String>,
        /// Stable ID for retries of this outcome on this problem.
        #[arg(long)]
        event_id: Option<String>,
        /// Exact lesson version used, including a superseded version.
        #[arg(long)]
        lesson_id: Option<String>,
        /// Independent case where the lesson was tried.
        #[arg(long)]
        case_key: Option<String>,
    },
    /// Share a proven project lesson or restore project-only visibility.
    Promote {
        problem_id: String,
        #[arg(long, default_value_t = 2)]
        min_helped: u64,
        #[arg(long, default_value_t = 2)]
        min_distinct_cases: u64,
        /// Withdraw a shared lesson. Requires a reason.
        #[arg(long, requires = "reason")]
        demote: bool,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Retire a case, so `find` and `memory.md` stop showing its lessons.
    Retire {
        problem_id: String,
        #[arg(long)]
        reason: String,
        /// The case or document that replaces this one.
        #[arg(long)]
        superseded_by: Option<String>,
    },
    /// Review the stored cases: promote candidates, failing cases, counts.
    ///
    /// Cases that other projects share are included unless `--project-only`.
    Reflect {
        /// Consider only cases recorded in this project.
        #[arg(long)]
        project_only: bool,
        /// `helped` count from which a case is a promote candidate.
        #[arg(long, default_value_t = 5)]
        min_helped: u64,
        /// Most entries in each list.
        #[arg(short, long, default_value_t = 20)]
        limit: usize,
        /// Print a short text report instead of JSON.
        #[arg(long)]
        human: bool,
    },
    /// Execute an explicit check locally and store a receipt for one attempt.
    Check {
        attempt_id: String,
        /// Files whose contents are hashed before and after the check.
        #[arg(long)]
        evidence: Vec<PathBuf>,
        /// Command deadline, including output collection.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout_seconds: u64,
        /// Program and arguments to execute, after `--`. No implicit shell.
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<String>,
    },
    /// Export complete canonical cases, preserving IDs and provenance.
    Export {
        #[arg(required = true, num_args = 1..)]
        problem_ids: Vec<String>,
    },
    /// Import a canonical experience bundle without executing its commands.
    Import { input: PathBuf },
}

impl ExperienceCommand {
    /// True for the commands that store the first fact of a project: a flagless
    /// run of one creates the project scope (`memd experience note --emit`
    /// only prints and stores nothing).
    pub(super) fn first_write(&self) -> bool {
        matches!(self, Self::Record { .. } | Self::Note { emit: false, .. })
    }

    /// True for commands that only read the store.
    pub(super) fn reads_only(&self) -> bool {
        matches!(
            self,
            Self::Get { .. } | Self::Find { .. } | Self::Export { .. } | Self::Reflect { .. }
        )
    }
}

/// Operation names of the read-only experience commands.
pub(super) fn is_read_tool(tool: &str) -> bool {
    matches!(
        tool,
        "experience.get" | "experience.find" | "experience.export" | "experience.reflect"
    )
}

/// Handle `experience note --emit`: print the canonical case and report
/// whether the command is finished. This runs before tenant, project, and
/// store resolution because validating a file needs none of them.
pub fn emit_case_if_requested(cmd: &CliCommand) -> Result<bool> {
    let CliCommand::Experience {
        command: ExperienceCommand::Note {
            file, emit: true, ..
        },
        output,
        ..
    } = cmd
    else {
        return Ok(false);
    };
    let case = CaseFile::parse(&read_case_bytes(file)?)?;
    super::render::write_rendered(
        output.as_deref(),
        &(serde_json::to_string_pretty(&case)? + "\n"),
    )?;
    Ok(true)
}

/// Read a case file. `-` reads stdin. Reading stops one byte past
/// the limit, so an oversized file is rejected without loading all of it.
fn read_case_bytes(file: &Path) -> Result<Vec<u8>> {
    let limit = experience::MAX_CASE_BYTES as u64 + 1;
    let mut bytes = Vec::new();
    if file == Path::new("-") {
        std::io::stdin()
            .lock()
            .take(limit)
            .read_to_end(&mut bytes)?;
    } else {
        std::fs::File::open(file)?
            .take(limit)
            .read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

/// Read a JSON Lines file of cases. `-` reads stdin. Each line is checked
/// against the case size limit when it is stored.
fn read_jsonl(file: &Path) -> Result<String> {
    let mut text = String::new();
    if file == Path::new("-") {
        std::io::stdin().lock().read_to_string(&mut text)?;
    } else {
        std::fs::File::open(file)?.read_to_string(&mut text)?;
    }
    Ok(text)
}

/// Convert experience commands to the existing local operation transport.
///
/// Called before warm routing so a check runs in the requesting process.
pub async fn prepare_experience_command(
    cmd: CliCommand,
    data_dir: &Path,
    in_memory: bool,
) -> Result<CliCommand> {
    let CliCommand::Experience {
        tenant_id,
        project_id,
        command,
        output,
        warm,
    } = cmd
    else {
        return Ok(cmd);
    };
    let tenant_id = super::scope::require_tenant(tenant_id)?;
    let (tool, mut arguments) = match command {
        ExperienceCommand::Record { json, input } => (
            "experience.record",
            super::call::parse_call_arguments(json.as_deref(), input.as_deref())?,
        ),
        ExperienceCommand::Note {
            file,
            compact,
            jsonl: true,
            ..
        } => (
            "experience.note_batch",
            json!({"jsonl": read_jsonl(&file)?, "compact": compact}),
        ),
        ExperienceCommand::Note {
            file,
            emit: _,
            shared_id,
            event_id,
            compact,
            jsonl: false,
        } => (
            "experience.note",
            json!({
                "case": CaseFile::parse(&read_case_bytes(&file)?)?,
                "event_id": event_id,
                "shared_id": shared_id,
                "compact": compact,
            }),
        ),
        ExperienceCommand::Evolve {
            problem_id,
            event_id,
            file,
            compact,
            shared_id,
        } => (
            "experience.evolve",
            json!({
                "problem_id": problem_id,
                "case": CaseFile::parse_json(&read_case_bytes(&file)?)?,
                "event_id": event_id,
                "shared_id": shared_id,
                "compact": compact,
            }),
        ),
        ExperienceCommand::Get { problem_id } => {
            ("experience.get", json!({"problem_id": problem_id}))
        }
        ExperienceCommand::Find {
            query,
            machine,
            tool,
            version,
            project_only,
            limit,
            strict,
            include_retired,
            exclude_failing,
            human,
        } => (
            "experience.find",
            // The calling machine only ranks: as a `machine` filter it would
            // hide every lesson that was recorded on another machine.
            json!({
                "symptom": query,
                "machine": machine,
                "prefer_machine": super::provenance::origin_host(),
                "tool": tool,
                "version": version,
                "include_shared": !project_only,
                "limit": limit,
                "strict": strict,
                "include_retired": include_retired,
                "exclude_failing": exclude_failing,
                "human": human,
            }),
        ),
        ExperienceCommand::Outcome {
            problem_id,
            helped: _,
            failed,
            not_applicable,
            note,
            event_id,
            lesson_id,
            case_key,
        } => {
            let outcome = if failed {
                ExperienceOutcomeKind::Failed
            } else if not_applicable {
                ExperienceOutcomeKind::NotApplicable
            } else {
                ExperienceOutcomeKind::Helped
            };
            (
                "experience.outcome",
                json!({"problem_id": problem_id, "outcome": outcome, "note": note,
                    "event_id": event_id, "lesson_id": lesson_id, "case_key": case_key}),
            )
        }
        ExperienceCommand::Promote {
            problem_id,
            min_helped,
            min_distinct_cases,
            demote,
            reason,
        } => (
            "experience.promote",
            json!({"problem_id": problem_id, "min_helped": min_helped,
                "min_distinct_cases": min_distinct_cases, "demote": demote, "reason": reason}),
        ),
        ExperienceCommand::Retire {
            problem_id,
            reason,
            superseded_by,
        } => (
            "experience.retire",
            json!({
                "problem_id": problem_id,
                "reason": reason,
                "superseded_by": superseded_by,
            }),
        ),
        ExperienceCommand::Reflect {
            project_only,
            min_helped,
            limit,
            human,
        } => (
            "experience.reflect",
            json!({
                "project_only": project_only,
                "min_helped": min_helped,
                "limit": limit,
                "human": human,
            }),
        ),
        ExperienceCommand::Check {
            attempt_id,
            evidence,
            timeout_seconds,
            command,
        } => {
            if in_memory {
                return Err(MemdError::ValidationError(
                    "experience check requires a persistent attempt record".into(),
                ));
            }
            let receipt = super::experience_check::execute_check(
                data_dir,
                &tenant_id,
                project_id.as_deref(),
                attempt_id,
                evidence,
                timeout_seconds,
                command,
            )
            .await?;
            ("experience.record_check", json!({"receipt": receipt}))
        }
        ExperienceCommand::Export { problem_ids } => {
            ("experience.export", json!({"problem_ids": problem_ids}))
        }
        ExperienceCommand::Import { input } => (
            "experience.import",
            json!({"bundle": serde_json::from_str::<Value>(&std::fs::read_to_string(input)?)?}),
        ),
    };
    let object = arguments.as_object_mut().ok_or_else(|| {
        MemdError::ValidationError("experience arguments must be a JSON object".into())
    })?;
    object.insert("tenant_id".into(), json!(tenant_id));
    object.insert("project_id".into(), json!(project_id));
    Ok(CliCommand::Call {
        tool: tool.into(),
        json: Some(serde_json::to_string(&arguments)?),
        input: None,
        output,
        warm,
    })
}

#[derive(Deserialize)]
struct RecordRequest {
    #[serde(flatten)]
    context: ExperienceContext,
    event: RecordEvent,
}

#[derive(Deserialize)]
struct NoteRequest<C = CaseFile> {
    #[serde(flatten)]
    context: ExperienceContext,
    case: C,
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    shared_id: Option<String>,
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize)]
struct EvolveRequest {
    problem_id: String,
    #[serde(flatten)]
    note: NoteRequest<experience::EvolveCaseInput>,
}

#[derive(Deserialize)]
struct NoteBatchRequest {
    #[serde(flatten)]
    context: ExperienceContext,
    jsonl: String,
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize)]
struct FindRequest {
    #[serde(flatten)]
    query: LessonQuery,
    #[serde(default)]
    human: bool,
}

#[derive(Deserialize)]
struct OutcomeRequest {
    #[serde(flatten)]
    context: ExperienceContext,
    problem_id: String,
    outcome: ExperienceOutcomeKind,
    #[serde(flatten)]
    options: experience::OutcomeOptions,
}

#[derive(Deserialize)]
struct PromoteRequest {
    #[serde(flatten)]
    context: ExperienceContext,
    problem_id: String,
    #[serde(flatten)]
    options: experience::PromotionOptions,
}

#[derive(Deserialize)]
struct RetireRequest {
    #[serde(flatten)]
    context: ExperienceContext,
    problem_id: String,
    reason: String,
    #[serde(default)]
    superseded_by: Option<String>,
}

#[derive(Deserialize)]
struct ReflectRequest {
    #[serde(flatten)]
    query: ReflectQuery,
    #[serde(default)]
    human: bool,
}

#[derive(Deserialize)]
struct CheckRequest {
    #[serde(flatten)]
    context: ExperienceContext,
    receipt: CheckReceipt,
}

#[derive(Deserialize)]
struct CaseRequest {
    tenant_id: TenantId,
    #[serde(default)]
    project_id: ProjectId,
    problem_id: String,
}

#[derive(Deserialize)]
struct ExportRequest {
    tenant_id: TenantId,
    #[serde(default)]
    project_id: ProjectId,
    problem_ids: Vec<String>,
}

#[derive(Deserialize)]
struct ImportRequest {
    tenant_id: TenantId,
    #[serde(default)]
    project_id: ProjectId,
    bundle: ExperienceBundleV1,
}

pub(super) async fn call<S: Store>(store: &S, tool: &str, arguments: Value) -> Result<Value> {
    let mut payload = match tool {
        "experience.record" => {
            let request: RecordRequest = serde_json::from_value(arguments)?;
            serde_json::to_value(experience::record(store, request.context, request.event).await?)?
        }
        "experience.record_check" => {
            let request: CheckRequest = serde_json::from_value(arguments)?;
            serde_json::to_value(
                experience::record_check(store, request.context, request.receipt).await?,
            )?
        }
        "experience.note" => {
            let request: NoteRequest = serde_json::from_value(arguments)?;
            serde_json::to_value(
                experience::record_case_with_id(
                    store,
                    request.context,
                    request.case,
                    request.shared_id.as_deref(),
                    request.compact,
                    request.event_id,
                )
                .await?,
            )?
        }
        "experience.evolve" => {
            let EvolveRequest { problem_id, note } = serde_json::from_value(arguments)?;
            serde_json::to_value(
                experience::evolve_case_with_id(
                    store,
                    note.context,
                    &problem_id,
                    note.case,
                    note.shared_id.as_deref(),
                    note.compact,
                    note.event_id,
                )
                .await?,
            )?
        }
        "experience.get" => {
            let request: CaseRequest = serde_json::from_value(arguments)?;
            let case =
                experience::resolve_case(store, &request.tenant_id, &request.problem_id).await?;
            // Another project reads a case only through its shared lessons.
            let other_project = request.project_id.as_option().is_some()
                && request.project_id != case.problem.project_id;
            let case = if other_project {
                if !case.is_shared() {
                    require_project(&request.project_id, &case.problem.project_id)?;
                }
                case.shared_view()
            } else {
                case
            };
            serde_json::to_value(case)?
        }
        "experience.note_batch" => {
            let request: NoteBatchRequest = serde_json::from_value(arguments)?;
            serde_json::to_value(
                experience::record_cases_jsonl(
                    store,
                    request.context,
                    &request.jsonl,
                    request.compact,
                )
                .await?,
            )?
        }
        "experience.find" => {
            let request: FindRequest = serde_json::from_value(arguments)?;
            let tenant_id = request.query.tenant_id.clone();
            let recall = experience::retrieve_lessons(store, request.query).await?;
            if request.human {
                Value::String(
                    super::experience_human::render_recall(store, &tenant_id, &recall).await?,
                )
            } else {
                serde_json::to_value(recall)?
            }
        }
        "experience.outcome" => {
            let request: OutcomeRequest = serde_json::from_value(arguments)?;
            serde_json::to_value(
                experience::record_outcome_with_options(
                    store,
                    request.context,
                    &request.problem_id,
                    request.outcome,
                    request.options,
                )
                .await?,
            )?
        }
        "experience.promote" => {
            let request: PromoteRequest = serde_json::from_value(arguments)?;
            serde_json::to_value(
                experience::promote(store, request.context, &request.problem_id, request.options)
                    .await?,
            )?
        }
        "experience.retire" => {
            let request: RetireRequest = serde_json::from_value(arguments)?;
            serde_json::to_value(
                experience::retire_case(
                    store,
                    request.context,
                    &request.problem_id,
                    request.reason,
                    request.superseded_by,
                )
                .await?,
            )?
        }
        "experience.reflect" => {
            let request: ReflectRequest = serde_json::from_value(arguments)?;
            let reflection = experience::reflect(store, request.query).await?;
            if request.human {
                Value::String(super::experience_human::render_reflection(&reflection))
            } else {
                serde_json::to_value(reflection)?
            }
        }
        "experience.export" => {
            let request: ExportRequest = serde_json::from_value(arguments)?;
            let bundle =
                experience::export_bundle(store, &request.tenant_id, &request.problem_ids).await?;
            for artifact in &bundle.artifacts {
                require_project(&request.project_id, &artifact.project_id)?;
            }
            serde_json::to_value(bundle)?
        }
        "experience.import" => {
            let request: ImportRequest = serde_json::from_value(arguments)?;
            for artifact in &request.bundle.artifacts {
                require_project(&request.project_id, &artifact.project_id)?;
            }
            serde_json::to_value(
                experience::import_bundle(store, &request.tenant_id, request.bundle).await?,
            )?
        }
        _ => {
            return Err(MemdError::ValidationError(format!(
                "unknown experience operation: {tool}"
            )))
        }
    };
    // Retain the v2.0.0 spelling alongside the common write response field.
    if matches!(tool, "experience.note" | "experience.evolve") {
        payload["replayed"] = payload["replay"].clone();
    }
    Ok(json!({"content": [{"type": "text", "text": serde_json::to_string(&payload)?}]}))
}

fn require_project(requested: &ProjectId, actual: &ProjectId) -> Result<()> {
    if requested.as_option().is_some() && requested != actual {
        return Err(MemdError::ValidationError(
            "experience belongs to another project".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{StoreAccess, WarmMode};

    fn experience(command: ExperienceCommand) -> CliCommand {
        CliCommand::Experience {
            tenant_id: Some("tenant".to_string()),
            project_id: Some("project".to_string()),
            command,
            output: None,
            warm: WarmMode::Off,
        }
    }

    fn find() -> ExperienceCommand {
        ExperienceCommand::Find {
            query: "error words".to_string(),
            machine: None,
            tool: None,
            version: None,
            project_only: false,
            limit: 5,
            strict: false,
            include_retired: false,
            exclude_failing: false,
            human: false,
        }
    }

    #[tokio::test]
    async fn only_find_get_export_and_reflect_open_the_store_read_only() {
        let reads = [
            find(),
            ExperienceCommand::Get {
                problem_id: "p".to_string(),
            },
            ExperienceCommand::Export {
                problem_ids: vec!["p".to_string()],
            },
            ExperienceCommand::Reflect {
                project_only: false,
                min_helped: 5,
                limit: 20,
                human: false,
            },
        ];
        let writes = [
            ExperienceCommand::Record {
                json: Some("{}".to_string()),
                input: None,
            },
            ExperienceCommand::Import {
                input: PathBuf::from("bundle.json"),
            },
            ExperienceCommand::Note {
                file: PathBuf::from("case.json"),
                emit: false,
                event_id: None,
                shared_id: None,
                compact: false,
                jsonl: false,
            },
            ExperienceCommand::Outcome {
                problem_id: "p".to_string(),
                helped: true,
                failed: false,
                not_applicable: false,
                note: None,
                event_id: None,
                lesson_id: None,
                case_key: None,
            },
            ExperienceCommand::Evolve {
                problem_id: "p".to_string(),
                event_id: None,
                file: PathBuf::from("case.json"),
                compact: false,
                shared_id: None,
            },
            ExperienceCommand::Promote {
                problem_id: "p".to_string(),
                min_helped: 2,
                min_distinct_cases: 2,
                demote: false,
                reason: None,
            },
            ExperienceCommand::Retire {
                problem_id: "p".to_string(),
                reason: "obsolete".to_string(),
                superseded_by: None,
            },
        ];
        for command in reads {
            let cmd = experience(command);
            assert_eq!(cmd.store_access(), StoreAccess::ReadOnly);
            // The rewrite into a structured call must keep the access level.
            let call = prepare_experience_command(cmd, Path::new("unused"), true)
                .await
                .unwrap();
            assert!(matches!(call, CliCommand::Call { .. }));
            assert_eq!(call.store_access(), StoreAccess::ReadOnly);
        }
        for command in writes {
            assert_eq!(experience(command).store_access(), StoreAccess::Writer);
        }
        let write_call = CliCommand::Call {
            tool: "experience.record".to_string(),
            json: None,
            input: None,
            output: None,
            warm: WarmMode::Off,
        };
        assert_eq!(write_call.store_access(), StoreAccess::Writer);
    }

    /// The calling machine must only rank lessons. As the `machine` filter it
    /// hid every lesson that was recorded on another machine.
    #[tokio::test]
    async fn find_passes_the_calling_machine_as_a_preference_not_a_filter() {
        let arguments = |command| async move {
            let call = prepare_experience_command(experience(command), Path::new("unused"), true)
                .await
                .unwrap();
            let CliCommand::Call { json, .. } = call else {
                panic!("find becomes a structured call");
            };
            serde_json::from_str::<Value>(&json.unwrap()).unwrap()
        };

        let flagless = arguments(find()).await;
        assert!(flagless["machine"].is_null(), "{flagless}");
        assert_eq!(
            flagless["prefer_machine"],
            json!(crate::cli::provenance::origin_host())
        );
        assert_eq!(flagless["strict"], false);

        let ExperienceCommand::Find {
            query,
            tool,
            version,
            project_only,
            limit,
            ..
        } = find()
        else {
            unreachable!()
        };
        let explicit = arguments(ExperienceCommand::Find {
            query,
            machine: Some("dori".to_string()),
            tool,
            version,
            project_only,
            limit,
            strict: true,
            include_retired: true,
            exclude_failing: true,
            human: true,
        })
        .await;
        assert_eq!(explicit["machine"], "dori");
        assert_eq!(explicit["strict"], true);
        assert_eq!(explicit["include_retired"], true);
        assert_eq!(explicit["exclude_failing"], true);
        assert_eq!(explicit["human"], true);
    }
}
