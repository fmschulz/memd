//! Text output of `experience find --human` and `experience reflect --human`.
//!
//! Stored text passes through `inert_text`, as in `memory.md`: an agent reads
//! this output as context, so a stored value must stay one inert line.

use super::memory_md::{evidence_label, inert_text, lesson_conditions, lesson_guidance, ID_CHARS};
use crate::error::Result;
use crate::experience::{
    self, lesson_from_event, ApplicableLesson, ExperienceEvent, LessonRecall, OutcomeCounts,
    RecallAbstention, ReflectCase, Reflection,
};
use crate::store::Store;
use crate::types::TenantId;

const PROBLEM_CHARS: usize = 200;
const REASON_CHARS: usize = 200;

/// The lessons of a recall, best first, or the reason there is none.
pub(super) async fn render_recall<S: Store>(
    store: &S,
    tenant_id: &TenantId,
    recall: &LessonRecall,
) -> Result<String> {
    let lessons = match recall {
        LessonRecall::Matches { lessons } => lessons,
        LessonRecall::Abstain { reason } => return Ok(render_abstention(reason)),
    };
    let mut out = String::new();
    for (index, item) in lessons.iter().enumerate() {
        let Some(lesson) = item
            .artifact
            .experience
            .as_ref()
            .and_then(lesson_from_event)
        else {
            continue;
        };
        out.push_str(&format!("{}. {}\n", index + 1, lesson_guidance(lesson)));
        let problem = experience::get(store, tenant_id, &lesson.problem_id).await?;
        if let Some(ExperienceEvent::Problem { description, .. }) = problem
            .as_ref()
            .and_then(|problem| problem.experience.as_ref())
        {
            out.push_str(&format!(
                "   problem: {}\n",
                inert_text(description, PROBLEM_CHARS)
            ));
        }
        if !item.failed_attempts.is_empty() {
            let actions = item
                .failed_attempts
                .iter()
                .map(|action| inert_text(action, 100))
                .collect::<Vec<_>>();
            out.push_str(&format!("   avoid: {}\n", actions.join(" | ")));
        }
        out.push_str(&format!(
            "   case: {}\n",
            case_label(&lesson.problem_id, item.shared_id.as_deref())
        ));
        for part in lesson_conditions(lesson) {
            out.push_str(&format!("   {part}\n"));
        }
        if !item.unverified_conditions.is_empty() {
            out.push_str(&format!(
                "   unverified: {} (pass {} to check)\n",
                item.unverified_conditions.join(", "),
                item.unverified_conditions
                    .iter()
                    .map(|field| format!("--{field}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        out.push_str(&format!(
            "   evidence: {}; {}\n",
            evidence_label(item.evidence),
            outcomes_label(item.outcomes.unwrap_or_default())
        ));
        if let Some(retired) = &item.retired {
            out.push_str(&format!(
                "   retired: {}\n",
                inert_text(&retired.reason, REASON_CHARS)
            ));
        }
        out.push_str(&format!("   match: {}\n", match_label(item)));
    }
    Ok(out)
}

fn render_abstention(reason: &RecallAbstention) -> String {
    match reason {
        RecallAbstention::NoMatch => "No lesson matches.\n".to_string(),
        RecallAbstention::UnknownRequiredCondition { fields } => format!(
            "No lesson returned: matching lessons state conditions that were not passed ({}). \
             Pass them, or drop --strict.\n",
            fields.join(", ")
        ),
        RecallAbstention::Conflict { lesson_ids } => format!(
            "No lesson returned: current lessons conflict ({}). Read the case with \
             memd experience get and record a correction.\n",
            lesson_ids
                .iter()
                .map(|id| inert_text(id, ID_CHARS))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn case_label(problem_id: &str, shared_id: Option<&str>) -> String {
    let problem_id = inert_text(problem_id, ID_CHARS);
    match shared_id {
        Some(shared_id) => format!("{problem_id} (shared {})", inert_text(shared_id, ID_CHARS)),
        None => problem_id,
    }
}

fn outcomes_label(outcomes: OutcomeCounts) -> String {
    if outcomes.is_zero() {
        return "no recorded reuse".to_string();
    }
    format!(
        "helped {}, failed {}, not applicable {}",
        outcomes.helped, outcomes.failed, outcomes.not_applicable
    )
}

fn match_label(item: &ApplicableLesson) -> String {
    match item.semantic_score {
        Some(score) => format!("words {}, search score {score:.2}", item.lexical_score),
        None => format!("words {}", item.lexical_score),
    }
}

/// The counts and the two lists of a reflection.
pub(super) fn render_reflection(reflection: &Reflection) -> String {
    let mut out = format!(
        "Cases: {} active, {} retired. Evidence: {} executed, {} observed. Never reused: {}.\n",
        reflection.active_count,
        reflection.retired_count,
        reflection.executed_count,
        reflection.unverified_observed_count,
        reflection.zero_reuse_count
    );
    for (title, cases) in [
        ("Promote candidates", &reflection.promote_candidates),
        ("Failing cases", &reflection.failing_cases),
    ] {
        out.push_str(&format!("\n{title}:\n"));
        if cases.is_empty() {
            out.push_str("   none\n");
        }
        for (index, case) in cases.iter().enumerate() {
            render_reflect_case(&mut out, index + 1, case);
        }
    }
    out
}

fn render_reflect_case(out: &mut String, index: usize, case: &ReflectCase) {
    out.push_str(&format!(
        "{index}. {}\n   problem: {}\n   case: {}; project {}\n",
        inert_text(&case.guidance, 320),
        inert_text(&case.problem, PROBLEM_CHARS),
        case_label(&case.problem_id, case.shared_id.as_deref()),
        inert_text(case.project_id.as_option().unwrap_or("<none>"), ID_CHARS)
    ));
    let mut signal = vec![
        format!("evidence: {}", evidence_label(case.evidence)),
        outcomes_label(case.outcomes),
    ];
    if case.cluster_size > 1 {
        signal.push(format!("{} similar cases", case.cluster_size));
    }
    out.push_str(&format!("   {}\n", signal.join("; ")));
}
