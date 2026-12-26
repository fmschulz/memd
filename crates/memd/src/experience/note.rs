//! One-call capture of a solved problem from a case file.
//!
//! The case file is the exchange format shared with other tools (see
//! `docs/experience-memory.md`). [`record_case`] turns it into the same
//! typed records the four-step audit path writes: a problem, one attempt per
//! failed approach plus one for the fix, a check on the fix, and a lesson.

use std::collections::{BTreeMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::recall::{lesson_artifacts, EXHAUSTIVE_LIMIT};
use super::{
    current_attempt, ensure_project, event_time, get_experience, lesson_from_event,
    record_correction, record_lesson, record_observed_check_unlocked, record_unlocked,
    required_event, resolve_case, sort_artifacts, validation, CheckReceipt, ConditionalLesson,
    ExperienceCase, ExperienceContext, ExperienceEvent, LessonApplicability, LessonEvidence,
    LessonVisibility, LessonWrite, ObservedCheck, RecordEvent, EXPERIENCE_MUTATIONS, TASK_PREFIX,
};
use crate::error::Result;
use crate::store::Store;
use crate::task_memory::TaskArtifact;

/// Largest accepted case file, in bytes.
pub const MAX_CASE_BYTES: usize = 32 * 1024;
const SHARED_ID_PREFIX: &str = "agentdash:";

/// A solved problem as an agent writes it. Unknown fields are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseFile {
    pub problem: String,
    pub symptoms: Vec<String>,
    #[serde(default)]
    pub failed: Vec<String>,
    pub fix: String,
    pub check: CaseCheck,
    #[serde(default)]
    pub applies_when: BTreeMap<String, String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default = "shared")]
    pub visibility: LessonVisibility,
}

/// How the fix was verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseCheck {
    pub method: CheckMethod,
    pub result: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub command: Option<String>,
    /// ID of a passing memd check receipt. Only valid with `executed`.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub receipt_id: Option<String>,
}

/// Deserialize an optional field that must be left out or given a value.
/// Without this, serde reads an explicit `null` as "absent".
fn present<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckMethod {
    Observed,
    Executed,
}

fn shared() -> LessonVisibility {
    LessonVisibility::Shared
}

impl CaseFile {
    fn observed_check(&self, attempt_id: String) -> ObservedCheck {
        ObservedCheck {
            attempt_id,
            result: self.check.result.clone(),
            command: self.check.command.clone(),
        }
    }

    /// Parse and validate a case file. The size limit applies to the raw bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let value = Self::parse_json(bytes)?;
        let case: Self = serde_json::from_value(value)
            .map_err(|error| validation(format!("invalid case file: {error}")))?;
        case.validate()?;
        Ok(case)
    }

    /// Preserve omitted fields until the receiving operation applies its defaults.
    pub(crate) fn parse_json(bytes: &[u8]) -> Result<serde_json::Value> {
        if bytes.len() > MAX_CASE_BYTES {
            return Err(validation(format!(
                "case file is {} bytes; the limit is 32 KiB",
                bytes.len()
            )));
        }
        let value: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|error| validation(format!("invalid case file: {error}")))?;
        reject_nulls(&value, "")?;
        Ok(value)
    }

    /// Check every field against the exchange contract.
    pub fn validate(&self) -> Result<()> {
        text("problem", &self.problem, 300)?;
        items("symptoms", &self.symptoms, 1, 12, 80)?;
        items("failed", &self.failed, 0, 8, 300)?;
        text("fix", &self.fix, 1000)?;
        text("check.result", &self.check.result, 300)?;
        if let Some(command) = &self.check.command {
            text("check.command", command, 300)?;
        }
        if let Some(receipt_id) = &self.check.receipt_id {
            text("check.receipt_id", receipt_id, 80)?;
            if self.check.method != CheckMethod::Executed {
                return Err(validation("check.receipt_id requires method \"executed\""));
            }
        }
        if self.applies_when.len() > 8 {
            return Err(validation("applies_when may hold at most 8 keys"));
        }
        for (key, value) in &self.applies_when {
            if !is_condition_key(key) {
                return Err(validation(format!(
                    "applies_when key '{key}' must match ^[a-z][a-z0-9_]{{0,31}}$"
                )));
            }
            text(&format!("applies_when.{key}"), value, 80)?;
        }
        if self.applies_when.contains_key("version") && !self.applies_when.contains_key("tool") {
            return Err(validation(
                "applies_when.version requires applies_when.tool",
            ));
        }
        items("evidence", &self.evidence, 0, 8, 300)?;
        Ok(())
    }
}

/// An optional field is left out or given a value. An explicit `null` in the
/// case object or its `check` object is an error, like an unknown field, so a
/// file means one thing to every tool that reads it.
fn reject_nulls(value: &serde_json::Value, prefix: &str) -> Result<()> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    for (key, field) in object {
        if field.is_null() {
            return Err(validation(format!(
                "invalid case file: {prefix}{key} must be left out or have a value, not null"
            )));
        }
        if key == "check" && prefix.is_empty() {
            reject_nulls(field, "check.")?;
        }
    }
    Ok(())
}

fn text(field: &str, value: &str, max: usize) -> Result<()> {
    if value.trim().is_empty() || value.chars().count() > max {
        return Err(validation(format!(
            "{field} must be 1..{max} characters and not blank"
        )));
    }
    Ok(())
}

fn items(field: &str, values: &[String], min: usize, max: usize, each: usize) -> Result<()> {
    if values.len() < min || values.len() > max {
        return Err(validation(format!("{field} must hold {min}..{max} items")));
    }
    values
        .iter()
        .try_for_each(|value| text(&format!("{field} item"), value, each))
}

fn is_condition_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && key.len() <= 32
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// The ID of the case in an external exchange, from the `agentdash:<id>`
/// provenance that [`record_case`] stores.
pub(super) fn shared_id_of(artifact: &TaskArtifact) -> Option<String> {
    artifact
        .provenance
        .uri
        .as_deref()
        .and_then(|uri| uri.strip_prefix(SHARED_ID_PREFIX))
        .map(str::to_string)
}

pub(super) fn validate_shared_id(id: &str) -> Result<()> {
    let mut bytes = id.bytes();
    let valid = id.len() <= 80
        && bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(validation(
            "shared ID must be 1..80 characters of letters, digits, '.', '_' or '-'",
        ))
    }
}

/// What [`record_case`] stored, or found already stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoteOutcome {
    pub problem_id: String,
    pub attempt_ids: Vec<String>,
    pub check_id: String,
    pub lesson_id: String,
    pub evidence: LessonEvidence,
    /// True when the case was already stored and nothing was written.
    pub replay: bool,
    /// Chunk rows the store wrote for this call: one per searchable record,
    /// more when a long lesson is split. A compact case has one searchable
    /// record, the lesson. Zero for a replay.
    pub rows_written: usize,
}

/// An evolution keeps the original problem and skips repeated failures.
/// A receipt also replaces the submitted check. Bind the full typed input
/// to the key before those details are lost. CaseFile uses a sorted map.
pub(super) struct KeyedWrite {
    key: LessonWrite,
    case_sha256: String,
}

impl KeyedWrite {
    fn new(key: LessonWrite, case: &CaseFile, shared_id: Option<&str>) -> Result<Self> {
        let input = serde_json::to_vec(&(case, shared_id))?;
        Ok(Self {
            key,
            case_sha256: format!("{:x}", Sha256::digest(input)),
        })
    }

    pub(super) fn apply(self, artifact: &mut TaskArtifact) {
        artifact.lesson_write = Some(self.key);
        artifact.parameters = Some(serde_json::json!({"case_sha256": self.case_sha256}));
    }

    fn validate_replay(
        &self,
        artifact: &TaskArtifact,
        events: &[TaskArtifact],
        case: &CaseFile,
        context: &ExperienceContext,
    ) -> Result<()> {
        let lesson = lesson_from_event(required_event(artifact)?)
            .ok_or_else(|| validation("stored artifact is not a lesson"))?;
        let requested = context
            .provenance
            .uri
            .as_deref()
            .and_then(|uri| uri.strip_prefix(SHARED_ID_PREFIX));
        let inherits_id = matches!(self.key, LessonWrite::Evolve(_)) && requested.is_none();
        let same_input = match artifact
            .parameters
            .as_ref()
            .and_then(|p| p.get("case_sha256"))
        {
            Some(hash) => hash == &self.case_sha256,
            None => matches_recorded_input(artifact, events, case),
        };
        if !same_input
            || (!inherits_id && shared_id_of(artifact).as_deref() != requested)
            || !matches_checked_lesson(events, lesson, case)
        {
            return Err(validation("conflicting event_id replay"));
        }
        Ok(())
    }
}

/// For keys stored without a fingerprint, compare the inputs retained in
/// history. A note on a receipt reuses that receipt's problem and attempts.
fn matches_recorded_input(
    artifact: &TaskArtifact,
    events: &[TaskArtifact],
    case: &CaseFile,
) -> bool {
    let evolution = matches!(artifact.lesson_write, Some(LessonWrite::Evolve(_)));
    if !evolution && case.check.receipt_id.is_some() {
        return true;
    }
    let mut attempts = events
        .iter()
        .filter_map(|event| match &event.experience {
            Some(ExperienceEvent::Attempt {
                ordinal, action, ..
            }) if event_time(event) < event_time(artifact) => Some((*ordinal, action)),
            _ => None,
        })
        .collect::<Vec<_>>();
    if evolution {
        // History cannot distinguish a repeated failure from an omitted one.
        return case
            .failed
            .iter()
            .all(|failed| attempts.iter().any(|(_, action)| *action == failed));
    }
    attempts.sort_unstable_by_key(|(ordinal, _)| *ordinal);
    let same_problem = events.iter().any(|event| {
        matches!(&event.experience, Some(ExperienceEvent::Problem { description, .. })
            if *description == case.problem)
    });
    same_problem
        && attempts
            .into_iter()
            .map(|(_, action)| action)
            .eq(case.failed.iter().chain([&case.fix]))
}

/// Store a case file as problem, attempts, check, and lesson.
///
/// Every input is validated before the first write, and the mutation lock is
/// held across the whole sequence, so concurrent notes cannot interleave.
///
/// The check decides the lesson's evidence label:
/// * `observed`, or `executed` without `receipt_id`: memd saw no command run,
///   so the check is an [`ObservedCheck`] and the lesson reads `observed`.
/// * `executed` with `receipt_id`: the receipt must be a passing check already
///   in this store. The lesson is added to that receipt's problem, which keeps
///   its own attempts, and reads `executed`.
///
/// A call is a replay only when it repeats a stored submission, and then it
/// writes nothing and returns the stored case:
/// * With `shared_id`, the artifacts carry `agentdash:<id>` as provenance, and
///   a stored lesson with the same ID is the same submission. The content is
///   not compared, and a different ID never matches.
/// * Without `shared_id`, a stored lesson in this project with the same
///   canonical content is the same submission: problem, symptoms, fix, check
///   (result and command, or the receipt), and `applies_when`. `failed`,
///   `evidence`, and `visibility` are not part of that content.
///
/// Anything else adds a case, or, for a receipt, a lesson on the receipt's
/// problem.
///
/// With `compact`, every event is still stored, but only the lesson gets a
/// searchable row. The replay rules above read lessons only, so they hold for
/// a compact case and for a case stored in full.
///
/// A crash between the writes leaves an unfinished case: a problem, maybe
/// attempts and a check, but no lesson. The same submission finishes it
/// instead of starting a second case. The lookup reads the artifact tables,
/// because a compact case has no row before its lesson. An unfinished case
/// matches when its problem, symptoms, attempts and check are a prefix of the
/// file's, and it carries the same `agentdash:<id>`, or none when the call has
/// no `shared_id`. The call
/// reuses the stored records, writes the missing ones, and returns
/// `replay: false` with the rows of this call only. A stored case that does
/// not match (other content under the same ID) is left alone and the call adds
/// a new case, as it did before.
pub async fn record_case<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    case: CaseFile,
    shared_id: Option<&str>,
    compact: bool,
) -> Result<NoteOutcome> {
    record_case_with_id(store, context, case, shared_id, compact, None).await
}

pub(crate) async fn record_case_with_id<S: Store + ?Sized>(
    store: &S,
    mut context: ExperienceContext,
    case: CaseFile,
    shared_id: Option<&str>,
    compact: bool,
    event_id: Option<String>,
) -> Result<NoteOutcome> {
    prepare_case(&mut context, &case, shared_id)?;
    if let Some(id) = &event_id {
        validation::validate_event_id(id)?;
    }

    let _guard = EXPERIENCE_MUTATIONS.lock().await;
    let write = event_id
        .map(|id| KeyedWrite::new(LessonWrite::Note(id), &case, shared_id))
        .transpose()?;
    if let Some(lesson) = find_replay(store, &context, &case, write.as_ref()).await? {
        return outcome_for(store, &context, &lesson, true, 0).await;
    }
    match (case.check.method, case.check.receipt_id.as_deref()) {
        (CheckMethod::Executed, Some(receipt_id)) => {
            attach_to_receipt(store, context, &case, receipt_id, write).await
        }
        _ => {
            let stored = find_unfinished(store, &context, &case).await?;
            write_case(store, context, &case, compact, stored, write).await
        }
    }
}

fn prepare_case(
    context: &mut ExperienceContext,
    case: &CaseFile,
    shared_id: Option<&str>,
) -> Result<()> {
    case.validate()?;
    if context.project_id.as_option().is_none() {
        return Err(validation(
            "experience cases require an explicit project_id",
        ));
    }
    if let Some(id) = shared_id {
        validate_shared_id(id)?;
        context.provenance.uri = Some(format!("{SHARED_ID_PREFIX}{id}"));
    }
    Ok(())
}

/// An omitted visibility on an evolution inherits the current scope. A typed
/// case already specifies its visibility.
pub struct EvolveCaseInput {
    case: CaseFile,
    inherit_visibility: bool,
}

impl<'de> Deserialize<'de> for EvolveCaseInput {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        Ok(Self {
            inherit_visibility: raw.get("visibility").is_none(),
            case: serde_json::from_value(raw).map_err(serde::de::Error::custom)?,
        })
    }
}

impl From<CaseFile> for EvolveCaseInput {
    fn from(case: CaseFile) -> Self {
        Self {
            case,
            inherit_visibility: false,
        }
    }
}

/// Records added by one evolution of an existing problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvolveOutcome {
    pub problem_id: String,
    pub superseded_lesson_ids: Vec<String>,
    pub appended_attempt_ids: Vec<String>,
    pub check_id: String,
    pub lesson_id: String,
    pub evidence: LessonEvidence,
    #[serde(default)]
    pub replay: bool,
    pub rows_written: usize,
}

/// Keep the exchange identity across corrections, even when the current
/// branches lack provenance. Check new claims across projects in this tenant.
async fn evolve_shared_id<S: Store + ?Sized>(
    store: &S,
    existing: &ExperienceCase,
    context: &ExperienceContext,
) -> Result<Option<String>> {
    let mut ids = existing
        .events
        .iter()
        .filter(|event| {
            matches!(
                event.experience,
                Some(
                    ExperienceEvent::Problem { .. }
                        | ExperienceEvent::Lesson(_)
                        | ExperienceEvent::Correction { .. }
                )
            )
        })
        .filter_map(shared_id_of);
    let previous = ids.next();
    if ids.any(|id| Some(&id) != previous.as_ref()) {
        return Err(validation(
            "cannot evolve a problem with conflicting shared IDs",
        ));
    }
    let Some(id) = context
        .provenance
        .uri
        .as_deref()
        .and_then(|uri| uri.strip_prefix(SHARED_ID_PREFIX))
    else {
        return Ok(previous);
    };
    validate_shared_id(id)?;
    if let Some(previous) = previous {
        if previous != id {
            return Err(validation(format!(
                "cannot change shared ID '{previous}' to '{id}'"
            )));
        }
    }
    let lessons = lesson_artifacts(store, &context.tenant_id, None).await?;
    if lessons.iter().any(|artifact| {
        artifact.provenance.uri == context.provenance.uri
            && artifact
                .experience
                .as_ref()
                .and_then(super::problem_id)
                .is_some_and(|problem| problem != existing.problem.artifact_id)
    }) {
        return Err(validation(format!(
            "shared ID '{id}' already belongs to another problem"
        )));
    }
    Ok(Some(id.to_owned()))
}

fn evolution_replay(
    existing: &ExperienceCase,
    case: &CaseFile,
    shared_id: Option<&str>,
) -> Option<EvolveOutcome> {
    let [head] = existing.current_lessons.as_slice() else {
        return None;
    };
    let lesson = lesson_from_event(head.experience.as_ref()?)?;
    if !existing.lesson_conflicts.is_empty()
        || shared_id_of(head).as_deref() != shared_id
        || !matches_checked_lesson(&existing.events, lesson, case)
    {
        return None;
    }
    Some(replayed_evolution(head, lesson))
}

fn matches_checked_lesson(
    events: &[TaskArtifact],
    lesson: &ConditionalLesson,
    case: &CaseFile,
) -> bool {
    let check_id = &lesson.supporting_check_id;
    if *lesson != lesson_from_case(case, &lesson.problem_id, check_id, lesson.evidence) {
        return false;
    }
    if let Some(id) = &case.check.receipt_id {
        return lesson.evidence == LessonEvidence::Executed && id == check_id;
    }
    let check = events.iter().find(|event| event.artifact_id == *check_id);
    matches!(
        check.and_then(|event| event.experience.as_ref()),
        Some(ExperienceEvent::ObservedCheck(observed))
            if observed.result == case.check.result && observed.command == case.check.command
    )
}

fn replayed_evolution(head: &TaskArtifact, lesson: &ConditionalLesson) -> EvolveOutcome {
    EvolveOutcome {
        problem_id: lesson.problem_id.clone(),
        superseded_lesson_ids: Vec::new(),
        appended_attempt_ids: Vec::new(),
        check_id: lesson.supporting_check_id.clone(),
        lesson_id: head.artifact_id.clone(),
        evidence: lesson.evidence,
        replay: true,
        rows_written: 0,
    }
}

/// Keep the original problem and history, replacing all current guidance with
/// one lesson. A passing receipt reuses its attempt and check.
pub async fn evolve_case<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    problem_id: &str,
    input: impl Into<EvolveCaseInput>,
    shared_id: Option<&str>,
    compact: bool,
) -> Result<EvolveOutcome> {
    evolve_case_with_id(
        store,
        context,
        problem_id,
        input.into(),
        shared_id,
        compact,
        None,
    )
    .await
}

pub(crate) async fn evolve_case_with_id<S: Store + ?Sized>(
    store: &S,
    mut context: ExperienceContext,
    problem_id: &str,
    input: EvolveCaseInput,
    shared_id: Option<&str>,
    compact: bool,
    event_id: Option<String>,
) -> Result<EvolveOutcome> {
    let EvolveCaseInput {
        mut case,
        inherit_visibility,
    } = input;
    prepare_case(&mut context, &case, shared_id)?;
    if let Some(id) = &event_id {
        validation::validate_event_id(id)?;
    }
    let _guard = EXPERIENCE_MUTATIONS.lock().await;
    let existing = resolve_case(store, &context.tenant_id, problem_id).await?;
    ensure_project(&context.project_id, &existing.problem.project_id)?;
    let key = event_id.map(LessonWrite::Evolve);
    if let Some(key) = &key {
        let mut replay = None;
        for event in existing
            .events
            .iter()
            .filter(|event| event.lesson_write.as_ref() == Some(key))
        {
            let lesson = lesson_from_event(required_event(event)?).expect("validated lesson write");
            // Later corrections and promotions must not change an inherited scope.
            if inherit_visibility {
                case.visibility = lesson.visibility;
            }
            let write = KeyedWrite::new(key.clone(), &case, shared_id)?;
            write.validate_replay(event, &existing.events, &case, &context)?;
            replay.get_or_insert_with(|| replayed_evolution(event, lesson));
        }
        if let Some(replay) = replay {
            return Ok(replay);
        }
    }
    if existing.retired.is_some() {
        return Err(validation(
            "cannot evolve a retired problem, create a new case or unretire this one first",
        ));
    }

    let head_ids = existing.lesson_head_ids();
    if inherit_visibility {
        // Tied heads are in lesson_conflicts even when current_lessons is empty.
        let private_head = existing
            .lesson_heads()
            .iter()
            .filter_map(|event| event.experience.as_ref().and_then(lesson_from_event))
            .any(|lesson| lesson.visibility == LessonVisibility::Project);
        if head_ids.is_empty() || private_head {
            case.visibility = LessonVisibility::Project;
        }
    }

    let write = key
        .map(|key| KeyedWrite::new(key, &case, shared_id))
        .transpose()?;
    let shared_id = evolve_shared_id(store, &existing, &context).await?;

    // resolve_case already verified the project and attempt chain of every
    // event. Reject a foreign or unusable receipt before appending anything.
    if let Some(id) = &case.check.receipt_id {
        let check = existing
            .events
            .iter()
            .find(|event| event.artifact_id == *id)
            .ok_or_else(|| {
                validation(format!(
                    "receipt '{id}' does not belong to problem '{problem_id}'"
                ))
            })?;
        passing_receipt(check)?;
    }
    let mut recorded: HashSet<_> = existing.failed_actions().into_iter().collect();
    let mut actions: Vec<_> = case
        .failed
        .iter()
        .filter(|action| recorded.insert(action.as_str()))
        .collect();
    // A new key identifies its own version even if the text is unchanged.
    // A content-only replay would forget the key after a later correction.
    if write.is_none() && actions.is_empty() {
        if let Some(replay) = evolution_replay(&existing, &case, shared_id.as_deref()) {
            return Ok(replay);
        }
    }
    if let Some(id) = shared_id {
        context.provenance.uri = Some(format!("{SHARED_ID_PREFIX}{id}"));
    }
    if case.check.receipt_id.is_none() {
        actions.push(&case.fix);
    }
    let previous = current_attempt(&existing.events)?.map(|attempt| attempt.artifact_id.clone());
    let mut clock = Clock::new(context.observed_at_ms);
    if let Some(last) = existing.events.last() {
        clock.not_before(event_time(last).saturating_add(1));
    }
    let ticks = actions.len() + usize::from(case.check.receipt_id.is_none()) + 1;
    if clock.0.checked_add(ticks as i64).is_none() {
        return Err(validation("experience observation time overflow"));
    }
    let (appended_attempt_ids, mut rows_written) = append_attempts(
        store, &context, &mut clock, problem_id, previous, actions, compact,
    )
    .await?;
    let (check_id, evidence) = match &case.check.receipt_id {
        Some(id) => (id.clone(), LessonEvidence::Executed),
        None => {
            let fix_id = appended_attempt_ids.last().expect("the fix was appended");
            let check = record_observed_check_unlocked(
                store,
                clock.tick(&context),
                case.observed_check(fix_id.clone()),
                !compact,
            )
            .await?;
            rows_written += check.rows;
            (check.artifact.artifact_id, LessonEvidence::Observed)
        }
    };
    let replacement = lesson_from_case(&case, problem_id, &check_id, evidence);
    let mut superseded_lesson_ids: Vec<_> = head_ids.into_iter().map(str::to_owned).collect();
    superseded_lesson_ids.sort();
    let lesson = match superseded_lesson_ids.split_first() {
        Some((first, others)) => {
            record_correction(
                store,
                clock.tick(&context),
                problem_id.to_string(),
                first.clone(),
                others.to_vec(),
                replacement,
                write,
            )
            .await?
        }
        None => record_lesson(store, clock.tick(&context), replacement, write).await?,
    };
    Ok(EvolveOutcome {
        problem_id: problem_id.to_string(),
        superseded_lesson_ids,
        appended_attempt_ids,
        check_id,
        lesson_id: lesson.artifact.artifact_id,
        evidence,
        replay: false,
        rows_written: rows_written + lesson.rows,
    })
}

/// The stored records of an unfinished case, in causal order.
#[derive(Default)]
struct Stored {
    problem: Option<TaskArtifact>,
    attempts: Vec<TaskArtifact>,
    check: Option<TaskArtifact>,
}

/// The unfinished case of this submission, or nothing stored (see
/// [`record_case`]). It reads the artifact tables, because a crash can leave a
/// compact case without any chunk row.
async fn find_unfinished<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    case: &CaseFile,
) -> Result<Stored> {
    let mut tasks = store
        .list_tasks(
            &context.tenant_id,
            context.project_id.as_option(),
            EXHAUSTIVE_LIMIT,
        )
        .await?;
    tasks.retain(|task| task.task_id.starts_with(TASK_PREFIX));
    // Stable pick when several unfinished cases match.
    tasks.sort_by(|left, right| left.task_id.cmp(&right.task_id));
    for task in tasks {
        let mut events = store
            .list_task_artifacts(&context.tenant_id, &task.task_id)
            .await?
            .into_iter()
            .filter(|artifact| artifact.experience.is_some())
            .collect::<Vec<_>>();
        sort_artifacts(&mut events);
        if let Some(stored) = unfinished_prefix(events, context, case) {
            return Ok(stored);
        }
    }
    Ok(Stored::default())
}

/// `events` as a [`Stored`] case when they are a prefix of `case`: a problem,
/// then the first attempts, then a check on the fix. A lesson, a correction,
/// any other record, or any difference from the file gives `None`.
fn unfinished_prefix(
    mut events: Vec<TaskArtifact>,
    context: &ExperienceContext,
    case: &CaseFile,
) -> Option<Stored> {
    let check = match events.last().and_then(|last| last.experience.as_ref()) {
        Some(ExperienceEvent::ObservedCheck(_)) => events.pop(),
        _ => None,
    };
    if events.is_empty() {
        return None;
    }
    let problem = events.remove(0);
    let Some(ExperienceEvent::Problem {
        description,
        symptom_terms,
    }) = problem.experience.as_ref()
    else {
        return None;
    };
    if *description != case.problem
        || *symptom_terms != case.symptoms
        || problem.project_id != context.project_id
    {
        return None;
    }
    // The same ID on both sides, or none on both: a note without an ID is not
    // the submission that left a case with one.
    if problem.provenance.uri != context.provenance.uri {
        return None;
    }
    let actions = case
        .failed
        .iter()
        .chain(std::iter::once(&case.fix))
        .collect::<Vec<_>>();
    if events.len() > actions.len() {
        return None;
    }
    for (attempt, action) in events.iter().zip(&actions) {
        match attempt.experience.as_ref() {
            Some(ExperienceEvent::Attempt { action: stored, .. }) if stored == *action => {}
            _ => return None,
        }
    }
    if let Some(check) = &check {
        let Some(ExperienceEvent::ObservedCheck(observed)) = check.experience.as_ref() else {
            return None;
        };
        let on_the_fix = events.len() == actions.len()
            && events.last().map(|attempt| attempt.artifact_id.as_str())
                == Some(observed.attempt_id.as_str());
        if !on_the_fix
            || observed.result != case.check.result
            || observed.command != case.check.command
        {
            return None;
        }
    }
    Some(Stored {
        problem: Some(problem),
        attempts: events,
        check,
    })
}

async fn append_attempts<'a, S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    clock: &mut Clock,
    problem_id: &str,
    mut previous_attempt_id: Option<String>,
    actions: impl IntoIterator<Item = &'a String>,
    compact: bool,
) -> Result<(Vec<String>, usize)> {
    let mut ids = Vec::new();
    let mut rows = 0;
    for action in actions {
        let written = record_unlocked(
            store,
            clock.tick(context),
            RecordEvent::Attempt {
                problem_id: problem_id.to_string(),
                previous_attempt_id,
                action: action.clone(),
            },
            !compact,
        )
        .await?;
        rows += written.rows;
        previous_attempt_id = Some(written.artifact.artifact_id.clone());
        ids.push(written.artifact.artifact_id);
    }
    Ok((ids, rows))
}

/// Write the records of the case that `stored` does not hold yet.
async fn write_case<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    case: &CaseFile,
    compact: bool,
    stored: Stored,
    write: Option<KeyedWrite>,
) -> Result<NoteOutcome> {
    let mut clock = Clock::new(context.observed_at_ms);
    if let Some(last) = stored
        .check
        .iter()
        .chain(stored.attempts.last())
        .chain(stored.problem.as_ref())
        .map(event_time)
        .max()
    {
        // The new records must not predate the stored ones.
        clock.not_before(last + 1);
    }
    let mut rows_written = 0;

    let problem = match stored.problem {
        Some(problem) => problem,
        None => {
            let written = record_unlocked(
                store,
                clock.tick(&context),
                RecordEvent::Problem {
                    description: case.problem.clone(),
                    symptom_terms: case.symptoms.clone(),
                },
                !compact,
            )
            .await?;
            rows_written += written.rows;
            written.artifact
        }
    };

    let mut attempt_ids: Vec<String> = stored
        .attempts
        .iter()
        .map(|attempt| attempt.artifact_id.clone())
        .collect();
    let actions = case
        .failed
        .iter()
        .chain(std::iter::once(&case.fix))
        .skip(attempt_ids.len());
    let (appended, rows) = append_attempts(
        store,
        &context,
        &mut clock,
        &problem.artifact_id,
        attempt_ids.last().cloned(),
        actions,
        compact,
    )
    .await?;
    attempt_ids.extend(appended);
    rows_written += rows;
    let fix_attempt_id = attempt_ids.last().cloned().expect("the fix is an attempt");

    let check = match stored.check {
        Some(check) => check,
        None => {
            let written = record_observed_check_unlocked(
                store,
                clock.tick(&context),
                case.observed_check(fix_attempt_id),
                !compact,
            )
            .await?;
            rows_written += written.rows;
            written.artifact
        }
    };
    let lesson = record_lesson(
        store,
        clock.tick(&context),
        lesson_from_case(
            case,
            &problem.artifact_id,
            &check.artifact_id,
            LessonEvidence::Observed,
        ),
        write,
    )
    .await?;
    Ok(NoteOutcome {
        problem_id: problem.artifact_id,
        attempt_ids,
        check_id: check.artifact_id,
        lesson_id: lesson.artifact.artifact_id,
        evidence: LessonEvidence::Observed,
        replay: false,
        rows_written: rows_written + lesson.rows,
    })
}

fn passing_receipt(check: &TaskArtifact) -> Result<&CheckReceipt> {
    let ExperienceEvent::Check(receipt) = required_event(check)? else {
        return Err(validation(format!(
            "artifact '{}' is not an executed check receipt",
            check.artifact_id
        )));
    };
    if !receipt.supports_lesson() {
        return Err(validation(
            "receipt must have exit_code 0, no timeout, complete output hashes, and unchanged source evidence",
        ));
    }
    Ok(receipt)
}

async fn attach_to_receipt<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    case: &CaseFile,
    receipt_id: &str,
    write: Option<KeyedWrite>,
) -> Result<NoteOutcome> {
    let check = get_experience(store, &context.tenant_id, receipt_id)
        .await?
        .ok_or_else(|| validation(format!("receipt '{receipt_id}' does not exist")))?;
    let receipt = passing_receipt(&check)?;
    ensure_project(&context.project_id, &check.project_id)?;
    let attempt = get_experience(store, &context.tenant_id, &receipt.attempt_id)
        .await?
        .ok_or_else(|| validation(format!("attempt '{}' does not exist", receipt.attempt_id)))?;
    let ExperienceEvent::Attempt { problem_id, .. } = required_event(&attempt)? else {
        return Err(validation(format!(
            "receipt '{receipt_id}' does not check an attempt"
        )));
    };

    let mut clock = Clock::new(context.observed_at_ms);
    let lesson = record_lesson(
        store,
        clock.tick(&context),
        lesson_from_case(case, problem_id, receipt_id, LessonEvidence::Executed),
        write,
    )
    .await?;
    outcome_for(store, &context, &lesson.artifact, false, lesson.rows).await
}

fn lesson_from_case(
    case: &CaseFile,
    problem_id: &str,
    check_id: &str,
    evidence: LessonEvidence,
) -> ConditionalLesson {
    let mut context = case.applies_when.clone();
    let applicability = LessonApplicability {
        machine: context.remove("machine"),
        tool: context.remove("tool"),
        version: context.remove("version"),
    };
    ConditionalLesson {
        problem_id: problem_id.to_string(),
        supporting_check_id: check_id.to_string(),
        guidance: case.fix.clone(),
        symptom_terms: case.symptoms.clone(),
        applicability,
        visibility: case.visibility,
        evidence,
        context,
        links: case.evidence.clone(),
        conflicts_with: Vec::new(),
    }
}

/// The stored lesson this call repeats, if any (see [`record_case`]).
async fn find_replay<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    case: &CaseFile,
    write: Option<&KeyedWrite>,
) -> Result<Option<TaskArtifact>> {
    // Note writes always commit a root lesson. Its key must survive even if
    // the lesson's last search projection is later purged.
    let mut lessons = if write.is_some() {
        store
            .list_artifacts_by_role(&context.tenant_id, super::ROLE_LESSON)
            .await?
    } else {
        lesson_artifacts(store, &context.tenant_id, context.project_id.as_option()).await?
    };
    lessons.retain(|artifact| artifact.project_id == context.project_id);
    // Stable pick when several stored lessons match.
    lessons.sort_by(|left, right| left.artifact_id.cmp(&right.artifact_id));

    if let Some(write) = write {
        let mut active = None;
        let mut retired = None;
        let mut shared_match = None;
        for artifact in lessons {
            let keyed = artifact.lesson_write.as_ref() == Some(&write.key);
            if !keyed
                && (shared_match.is_some()
                    || context.provenance.uri.is_none()
                    || artifact.provenance.uri != context.provenance.uri)
            {
                continue;
            }
            let events = store
                .list_task_artifacts(&context.tenant_id, &artifact.task_id)
                .await?;
            let is_retired = super::outcome::case_state(&events).retired.is_some();
            if !keyed {
                if !is_retired {
                    shared_match = Some((artifact, events));
                }
            } else if is_retired {
                // An active binding takes precedence over older retired ones.
                // Otherwise every retired binding must agree before a new write.
                let checked = write.validate_replay(&artifact, &events, case, context);
                if retired.is_none() || checked.is_err() {
                    retired = Some(checked.map(|()| artifact));
                }
            } else {
                write.validate_replay(&artifact, &events, case, context)?;
                active.get_or_insert(artifact);
            }
        }
        if active.is_some() {
            return Ok(active);
        }
        let retired = retired.transpose()?;
        if case.check.receipt_id.is_some() && retired.is_some() {
            // The receipt cannot move to a new problem.
            return Ok(retired);
        }
        if let Some((artifact, events)) = shared_match {
            write.validate_replay(&artifact, &events, case, context)?;
            return Ok(Some(artifact));
        }
        return Ok(None);
    }

    if let Some(uri) = context.provenance.uri.as_deref() {
        return Ok(lessons
            .into_iter()
            .find(|artifact| artifact.provenance.uri.as_deref() == Some(uri)));
    }
    for artifact in lessons {
        if has_same_content(store, context, case, &artifact).await? {
            return Ok(Some(artifact));
        }
    }
    Ok(None)
}

/// Compare a stored lesson with the canonical content of `case`. Cheap fields
/// come first, so the problem and the check load only for a close match.
async fn has_same_content<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    case: &CaseFile,
    artifact: &TaskArtifact,
) -> Result<bool> {
    let Some(lesson) = artifact.experience.as_ref().and_then(lesson_from_event) else {
        return Ok(false);
    };
    if lesson.guidance != case.fix
        || lesson.symptom_terms != case.symptoms
        || applies_when_of(lesson) != case.applies_when
    {
        return Ok(false);
    }
    let receipt_id = case
        .check
        .receipt_id
        .as_deref()
        .filter(|_| case.check.method == CheckMethod::Executed);
    if let Some(receipt_id) = receipt_id {
        // The lesson sits on the receipt's own problem, which the file does
        // not describe, so the receipt is the whole check and problem match.
        return Ok(lesson.supporting_check_id == receipt_id);
    }
    let Some(check) =
        get_experience(store, &context.tenant_id, &lesson.supporting_check_id).await?
    else {
        return Ok(false);
    };
    let Some(ExperienceEvent::ObservedCheck(observed)) = check.experience.as_ref() else {
        return Ok(false);
    };
    if observed.result != case.check.result || observed.command != case.check.command {
        return Ok(false);
    }
    let problem = get_experience(store, &context.tenant_id, &lesson.problem_id).await?;
    Ok(matches!(
        problem.as_ref().and_then(|problem| problem.experience.as_ref()),
        Some(ExperienceEvent::Problem { description, .. }) if *description == case.problem
    ))
}

/// The `applies_when` object a lesson was built from.
fn applies_when_of(lesson: &ConditionalLesson) -> BTreeMap<String, String> {
    let mut conditions = lesson.context.clone();
    for (key, value) in [
        ("machine", &lesson.applicability.machine),
        ("tool", &lesson.applicability.tool),
        ("version", &lesson.applicability.version),
    ] {
        if let Some(value) = value {
            conditions.insert(key.to_string(), value.clone());
        }
    }
    conditions
}

async fn outcome_for<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    lesson_artifact: &TaskArtifact,
    replay: bool,
    rows_written: usize,
) -> Result<NoteOutcome> {
    let lesson = lesson_from_event(required_event(lesson_artifact)?)
        .ok_or_else(|| validation("stored artifact is not a lesson"))?;
    let stored = resolve_case(store, &context.tenant_id, &lesson.problem_id).await?;
    let attempt_ids = stored
        .events
        .iter()
        .filter(|artifact| matches!(artifact.experience, Some(ExperienceEvent::Attempt { .. })))
        .map(|artifact| artifact.artifact_id.clone())
        .collect();
    Ok(NoteOutcome {
        problem_id: lesson.problem_id.clone(),
        attempt_ids,
        check_id: lesson.supporting_check_id.clone(),
        lesson_id: lesson_artifact.artifact_id.clone(),
        evidence: lesson.evidence,
        replay,
        rows_written,
    })
}

/// Hands out strictly increasing observation times, so the records of one
/// case order by cause even when they land in the same millisecond.
struct Clock(i64);

impl Clock {
    fn new(requested: Option<i64>) -> Self {
        Self(requested.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or(0)
        }))
    }

    /// Never hand out a time before `earliest`.
    fn not_before(&mut self, earliest: i64) {
        self.0 = self.0.max(earliest);
    }

    fn tick(&mut self, context: &ExperienceContext) -> ExperienceContext {
        let mut stamped = context.clone();
        stamped.observed_at_ms = Some(self.0);
        self.0 += 1;
        stamped
    }
}

#[cfg(test)]
mod finish_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal() -> serde_json::Value {
        serde_json::json!({
            "problem": "p",
            "symptoms": ["s"],
            "fix": "f",
            "check": {"method": "observed", "result": "r"}
        })
    }

    #[test]
    fn defaults_fill_in_and_visibility_is_shared() {
        let case = CaseFile::parse(minimal().to_string().as_bytes()).unwrap();
        assert!(case.failed.is_empty() && case.evidence.is_empty());
        assert!(case.applies_when.is_empty());
        assert_eq!(case.visibility, LessonVisibility::Shared);
    }

    #[test]
    fn a_null_optional_is_an_error_for_every_reader() {
        // The struct rejects null itself, so a case that arrives as arguments
        // to `experience.note` is held to the same rule as a parsed file.
        let mut value = minimal();
        value["check"]["command"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<CaseFile>(value.clone()).is_err());
        assert!(CaseFile::parse(value.to_string().as_bytes()).is_err());
        value["check"]["command"] = serde_json::json!("run it");
        value["check"]["receipt_id"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<CaseFile>(value).is_err());
    }

    #[test]
    fn length_counts_characters_not_bytes() {
        let mut value = minimal();
        value["symptoms"] = serde_json::json!(["é".repeat(80)]);
        assert!(CaseFile::parse(value.to_string().as_bytes()).is_ok());
        value["symptoms"] = serde_json::json!(["é".repeat(81)]);
        assert!(CaseFile::parse(value.to_string().as_bytes()).is_err());
    }

    #[test]
    fn condition_keys_follow_the_contract_pattern() {
        for good in ["a", "tool", "os_2", "a".repeat(32).as_str()] {
            assert!(is_condition_key(good), "{good}");
        }
        for bad in ["", "Tool", "2os", "a-b", "a".repeat(33).as_str()] {
            assert!(!is_condition_key(bad), "{bad}");
        }
    }

    #[test]
    fn shared_ids_are_path_safe() {
        assert!(validate_shared_id("EXP-17").is_ok());
        assert!(validate_shared_id("").is_err());
        assert!(validate_shared_id("a b").is_err());
        assert!(validate_shared_id("-lead").is_err());
        assert!(validate_shared_id(&"x".repeat(81)).is_err());
    }
}
