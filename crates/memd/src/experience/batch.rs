//! Record many case files from JSON Lines in one call.
//!
//! Each line is a case file, or an envelope that adds what an external
//! exchange knows about the case: its ID there, its project, its outcome
//! counts and whether it is retired.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::note::{shared_id_of, validate_shared_id};
use super::outcome::{sync_outcomes, sync_retirement};
use super::recall::EXHAUSTIVE_LIMIT;
use super::{
    lesson_from_event, record_case, require_text, resolve_case, validation, CaseFile,
    ExperienceContext, OutcomeCounts, EXPERIENCE_MUTATIONS, ROLE_LESSON,
};
use crate::error::Result;
use crate::store::Store;
use crate::task_memory::TaskSearchFilters;
use crate::types::ProjectId;

/// One line that wraps a case file. Unknown fields are rejected.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    case: serde_json::Value,
    #[serde(default)]
    shared_id: Option<String>,
    /// Project to record the case in; the project of the call when left out.
    #[serde(default)]
    project: Option<String>,
    /// Outcome counts of the exchange. They replace the synced baseline.
    #[serde(default)]
    outcomes: Option<OutcomeCounts>,
    /// An object retires the case, `false` makes it active, and `null` or no
    /// field leaves it as it is.
    #[serde(default)]
    retired: Option<RetiredField>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RetiredField {
    Flag(bool),
    Retired(RetiredSpec),
}

#[derive(Deserialize)]
struct RetiredSpec {
    reason: String,
    #[serde(default)]
    superseded_by: Option<String>,
}

/// What [`record_cases_jsonl`] did with the lines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BatchReport {
    /// Lines that are not blank.
    pub processed: usize,
    /// Lines that stored a new case.
    pub created: usize,
    /// Lines whose case was stored before and got new counts or a new
    /// retirement state.
    pub updated: usize,
    /// Lines whose case was stored before and did not change.
    pub replayed: usize,
    pub failed: usize,
    pub errors: Vec<BatchError>,
}

/// Why one line was not stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchError {
    /// 1-based line number in the input.
    pub line: usize,
    pub error: String,
}

enum LineResult {
    Created,
    Updated,
    Replayed,
}

/// Record every case of a JSON Lines text. A line that fails is reported and
/// does not stop the lines after it.
///
/// A line with a `shared_id` that the tenant already stores, in any project,
/// never adds a second case: the stored case is used, and only its outcome
/// baseline and retirement follow the line. A line without one is stored as
/// [`record_case`] stores it.
pub async fn record_cases_jsonl<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    jsonl: &str,
    compact: bool,
) -> Result<BatchReport> {
    let mut report = BatchReport::default();
    let mut shared_index = None;
    for (index, line) in jsonl.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        report.processed += 1;
        match record_line(store, &context, line, compact, &mut shared_index).await {
            Ok(LineResult::Created) => report.created += 1,
            Ok(LineResult::Updated) => report.updated += 1,
            Ok(LineResult::Replayed) => report.replayed += 1,
            Err(error) => {
                report.failed += 1;
                report.errors.push(BatchError {
                    line: index + 1,
                    error: error.to_string(),
                });
            }
        }
    }
    Ok(report)
}

async fn record_line<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    line: &str,
    compact: bool,
    shared_index: &mut Option<HashMap<String, String>>,
) -> Result<LineResult> {
    let value: serde_json::Value =
        serde_json::from_str(line).map_err(|error| validation(format!("invalid JSON: {error}")))?;
    let envelope = if value.get("case").is_some() {
        serde_json::from_value(value)
            .map_err(|error| validation(format!("invalid envelope: {error}")))?
    } else {
        Envelope {
            case: value,
            shared_id: None,
            project: None,
            outcomes: None,
            retired: None,
        }
    };
    let case = CaseFile::parse(&serde_json::to_vec(&envelope.case)?)?;
    let retired = match envelope.retired {
        None => None,
        Some(RetiredField::Flag(false)) => Some(None),
        Some(RetiredField::Flag(true)) => {
            return Err(validation(
                "retired must be false, null, or an object with a reason",
            ))
        }
        Some(RetiredField::Retired(spec)) => {
            require_text("retired.reason", &spec.reason)?;
            if let Some(reference) = spec.superseded_by.as_deref() {
                require_text("retired.superseded_by", reference)?;
            }
            Some(Some((spec.reason, spec.superseded_by)))
        }
    };
    let mut context = context.clone();
    if let Some(project) = envelope.project.as_deref() {
        ProjectId::validate(project)?;
        context.project_id = ProjectId::from(project);
    }

    let stored = match envelope.shared_id.as_deref() {
        Some(id) => {
            validate_shared_id(id)?;
            if shared_index.is_none() {
                *shared_index = Some(shared_cases(store, &context).await?);
            }
            shared_index
                .as_ref()
                .and_then(|index| index.get(id))
                .cloned()
        }
        None => None,
    };
    let (problem_id, mut result) = match stored {
        Some(problem_id) => (problem_id, LineResult::Replayed),
        None => {
            let note = record_case(
                store,
                context.clone(),
                case,
                envelope.shared_id.as_deref(),
                compact,
            )
            .await?;
            if let (Some(id), Some(index)) = (envelope.shared_id, shared_index.as_mut()) {
                index.insert(id, note.problem_id.clone());
            }
            let result = if note.replay {
                LineResult::Replayed
            } else {
                LineResult::Created
            };
            (note.problem_id, result)
        }
    };

    if envelope.outcomes.is_some() || retired.is_some() {
        let _guard = EXPERIENCE_MUTATIONS.lock().await;
        let case = resolve_case(store, &context.tenant_id, &problem_id).await?;
        let mut changed = false;
        if let Some(counts) = envelope.outcomes {
            changed |= sync_outcomes(store, &context, &case, counts).await?;
        }
        if let Some(wanted) = retired {
            changed |= sync_retirement(store, &context, &case, wanted).await?;
        }
        if changed && matches!(result, LineResult::Replayed) {
            result = LineResult::Updated;
        }
    }
    Ok(result)
}

/// Problem ID by shared ID, for every case of the tenant that carries one.
async fn shared_cases<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
) -> Result<HashMap<String, String>> {
    let filters = TaskSearchFilters {
        artifact_role: Some(ROLE_LESSON.to_string()),
        ..Default::default()
    };
    let chunk_ids = store
        .search_task_projection_chunk_ids(&context.tenant_id, &filters, EXHAUSTIVE_LIMIT)
        .await?;
    let mut lessons = store
        .resolve_artifacts_for_chunks(&context.tenant_id, &chunk_ids)
        .await?
        .into_values()
        .collect::<Vec<_>>();
    // Stable pick when several stored cases carry the same ID.
    lessons.sort_by(|left, right| right.artifact_id.cmp(&left.artifact_id));
    let mut index = HashMap::new();
    for artifact in lessons {
        let lesson = artifact.experience.as_ref().and_then(lesson_from_event);
        if let (Some(id), Some(lesson)) = (shared_id_of(&artifact), lesson) {
            index.insert(id, lesson.problem_id.clone());
        }
    }
    Ok(index)
}
