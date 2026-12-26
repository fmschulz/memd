//! Consolidated core experience memory tests: causal records, receipts,
//! conflicts, bundle export/import, concurrency, non-blocking recall,
//! outcomes, retirement, JSONL batch ingest, reflection, and host lessons.

use std::path::Path;

use memd::store::persistent::{PersistentStore, PersistentStoreConfig};

fn open_store(path: &Path) -> PersistentStore {
    PersistentStore::open(PersistentStoreConfig {
        data_dir: path.to_path_buf(),
        enable_dense_search: false,
        enable_hybrid_search: false,
        backfill_hnsw_on_startup: false,
        ..Default::default()
    })
    .unwrap()
}

fn chunk_rows(path: &Path) -> usize {
    let connection = rusqlite::Connection::open(path.join("metadata.db")).unwrap();
    connection
        .query_row("SELECT COUNT(*) FROM chunks", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap() as usize
}

mod memory {
    use std::sync::Arc;

    use memd::experience::{
        evolve_case, export_bundle, import_bundle, record, record_case, record_check, resolve_case,
        retire_case, retrieve_lessons, validate_check_target, CaseFile, CheckMethod, CheckReceipt,
        ConditionalLesson, ExperienceBundleV1, ExperienceContext, ExperienceEvent,
        ExperienceResolutionState, LessonApplicability, LessonEvidence, LessonQuery, LessonRecall,
        LessonVisibility, RecallAbstention, RecordEvent, SourceFingerprint,
        SourceFingerprintCoverage,
    };
    use memd::store::{MemoryStore, Store};
    use memd::task_memory::{
        build_task_projections_minimal, ArtifactKind, ExecutionContext, TaskArtifact,
    };
    use memd::types::{ProjectId, PromotionState, TenantId};

    use super::{chunk_rows, open_store};

    const START_MS: i64 = 1_800_000_000_000;

    #[test]
    fn task_artifact_without_experience_keeps_legacy_json_shape() {
        let artifact = TaskArtifact::new_task_start(tenant("legacy"));
        let json = serde_json::to_value(&artifact).unwrap();
        assert!(json.get("experience").is_none());

        let restored: TaskArtifact = serde_json::from_value(json).unwrap();
        assert!(restored.experience.is_none());
    }

    #[tokio::test]
    async fn causal_records_resolve_current_attempt_and_correction() {
        let store = MemoryStore::new();
        let problem = record_problem(&store, "project_a", START_MS).await;
        let attempt = record_attempt(&store, &problem, None, START_MS + 1).await;

        let target = validate_check_target(
            &store,
            &problem.tenant_id,
            &problem.project_id,
            &attempt.artifact_id,
        )
        .await
        .unwrap();
        assert_eq!(target.ordinal, 1);

        let check = record_check(
            &store,
            context("project_a", START_MS + 2),
            successful_receipt(&attempt.artifact_id, START_MS + 2),
        )
        .await
        .unwrap();
        assert_eq!(check.verification_status.as_deref(), Some("recorded_check"));

        let first_lesson = record(
            &store,
            context("project_a", START_MS + 3),
            RecordEvent::Lesson(lesson(
                &problem,
                &check,
                "Use the locked dependency graph",
                LessonVisibility::Project,
            )),
        )
        .await
        .unwrap();
        let case = resolve_case(&store, &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert_eq!(case.resolution_state, ExperienceResolutionState::Resolved);
        assert_eq!(
            case.current_lessons[0].artifact_id,
            first_lesson.artifact_id
        );

        let correction = record(
            &store,
            context("project_a", START_MS + 4),
            RecordEvent::Correction {
                problem_id: problem.artifact_id.clone(),
                supersedes_id: first_lesson.artifact_id.clone(),
                replacement: lesson(
                    &problem,
                    &check,
                    "Regenerate the lockfile before using the dependency graph",
                    LessonVisibility::Project,
                ),
            },
        )
        .await
        .unwrap();
        let case = resolve_case(&store, &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert_eq!(case.current_lessons[0].artifact_id, correction.artifact_id);

        let stale = record(
            &store,
            context("project_a", START_MS + 5),
            RecordEvent::Correction {
                problem_id: problem.artifact_id.clone(),
                supersedes_id: first_lesson.artifact_id,
                replacement: lesson(
                    &problem,
                    &check,
                    "Late stale guidance",
                    LessonVisibility::Project,
                ),
            },
        )
        .await
        .unwrap_err();
        assert!(stale.to_string().contains("not a current lesson head"));

        validate_check_target(
            &store,
            &problem.tenant_id,
            &problem.project_id,
            &attempt.artifact_id,
        )
        .await
        .unwrap();
        let second_attempt = record_attempt(
            &store,
            &problem,
            Some(attempt.artifact_id.clone()),
            START_MS + 6,
        )
        .await;
        assert!(matches!(
            second_attempt.experience,
            Some(ExperienceEvent::Attempt { ordinal: 2, .. })
        ));
        let stale_preflight = validate_check_target(
            &store,
            &problem.tenant_id,
            &problem.project_id,
            &attempt.artifact_id,
        )
        .await
        .unwrap_err();
        assert!(stale_preflight
            .to_string()
            .contains("not the current attempt"));

        let historical_check = record_check(
            &store,
            context("project_a", START_MS + 7),
            successful_receipt(&attempt.artifact_id, START_MS + 7),
        )
        .await
        .unwrap();
        assert_eq!(
            historical_check.reply_to_artifact_id.as_deref(),
            Some(attempt.artifact_id.as_str())
        );
        let case = resolve_case(&store, &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert_eq!(case.problem.status.as_deref(), Some("open"));
    }

    #[tokio::test]
    async fn lessons_require_complete_successful_receipts_and_exact_conditions() {
        let store = MemoryStore::new();
        let problem = record_problem(&store, "project_a", START_MS).await;
        let attempt = record_attempt(&store, &problem, None, START_MS + 1).await;
        let mut changed_receipt = successful_receipt(&attempt.artifact_id, START_MS + 2);
        changed_receipt.source_before = Some(fingerprint("a"));
        changed_receipt.source_after = Some(fingerprint("b"));
        let changed_check =
            record_check(&store, context("project_a", START_MS + 2), changed_receipt)
                .await
                .unwrap();
        assert_eq!(changed_check.status.as_deref(), Some("source_unverified"));
        let rejected = record(
            &store,
            context("project_a", START_MS + 3),
            RecordEvent::Lesson(lesson(
                &problem,
                &changed_check,
                "This must not resolve",
                LessonVisibility::Shared,
            )),
        )
        .await
        .unwrap_err();
        assert!(rejected.to_string().contains("supporting check must have"));

        let check = record_check(
            &store,
            context("project_a", START_MS + 4),
            successful_receipt(&attempt.artifact_id, START_MS + 4),
        )
        .await
        .unwrap();
        let shared_lesson = record(
            &store,
            context("project_a", START_MS + 5),
            RecordEvent::Lesson(lesson(
                &problem,
                &check,
                "Use cargo's locked dependency graph",
                LessonVisibility::Shared,
            )),
        )
        .await
        .unwrap();

        assert_eq!(
            recall(&store, "project_b", false, None, None, None).await,
            LessonRecall::Abstain {
                reason: RecallAbstention::NoMatch
            }
        );
        assert_eq!(
            recall(&store, "project_b", true, None, None, None).await,
            LessonRecall::Abstain {
                reason: RecallAbstention::UnknownRequiredCondition {
                    fields: vec![
                        "machine".to_string(),
                        "tool".to_string(),
                        "version".to_string()
                    ]
                }
            }
        );
        let matched = recall(
            &store,
            "project_b",
            true,
            Some("nelli-gpu"),
            Some("cargo"),
            Some("1.98.0"),
        )
        .await;
        let LessonRecall::Matches { lessons } = matched else {
            panic!("exact conditions should retrieve the shared lesson");
        };
        assert_eq!(lessons[0].artifact.artifact_id, shared_lesson.artifact_id);

        assert_eq!(
            recall(
                &store,
                "project_b",
                true,
                Some("fw13"),
                Some("cargo"),
                Some("1.98.0"),
            )
            .await,
            LessonRecall::Abstain {
                reason: RecallAbstention::NoMatch
            }
        );

        let stop_words_only = retrieve_lessons(
            &store,
            LessonQuery {
                tenant_id: problem.tenant_id.clone(),
                project_id: ProjectId::from("project_b"),
                symptom: "the and not a".to_string(),
                machine: Some("nelli-gpu".to_string()),
                tool: Some("cargo".to_string()),
                version: Some("1.98.0".to_string()),
                include_shared: true,
                limit: 5,
                strict: true,
                include_retired: false,
                exclude_failing: false,
                prefer_machine: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            stop_words_only,
            LessonRecall::Abstain {
                reason: RecallAbstention::NoMatch
            }
        );
    }

    #[tokio::test]
    async fn unknown_source_and_signal_termination_remain_non_supporting_receipts() {
        let store = MemoryStore::new();
        let problem = record_problem(&store, "project_a", START_MS).await;
        let attempt = record_attempt(&store, &problem, None, START_MS + 1).await;

        let mut unknown_source = successful_receipt(&attempt.artifact_id, START_MS + 2);
        unknown_source.source_before = None;
        unknown_source.source_after = None;
        let unknown_check =
            record_check(&store, context("project_a", START_MS + 2), unknown_source)
                .await
                .unwrap();
        assert_eq!(unknown_check.status.as_deref(), Some("source_unverified"));
        let rejected = record(
            &store,
            context("project_a", START_MS + 3),
            RecordEvent::Lesson(lesson(
                &problem,
                &unknown_check,
                "Unknown source cannot support this lesson",
                LessonVisibility::Project,
            )),
        )
        .await
        .unwrap_err();
        assert!(rejected.to_string().contains("unchanged source evidence"));

        let mut signaled = successful_receipt(&attempt.artifact_id, START_MS + 4);
        signaled.exit_code = None;
        let signal_check = record_check(&store, context("project_a", START_MS + 4), signaled)
            .await
            .unwrap();
        assert_eq!(signal_check.status.as_deref(), Some("failed"));
    }

    #[tokio::test]
    async fn explicit_current_conflicts_abstain() {
        let store = MemoryStore::new();
        let problem = record_problem(&store, "project_a", START_MS).await;
        let attempt = record_attempt(&store, &problem, None, START_MS + 1).await;
        let check = record_check(
            &store,
            context("project_a", START_MS + 2),
            successful_receipt(&attempt.artifact_id, START_MS + 2),
        )
        .await
        .unwrap();
        let first = record(
            &store,
            context("project_a", START_MS + 3),
            RecordEvent::Lesson(lesson(
                &problem,
                &check,
                "Pin cargo dependencies",
                LessonVisibility::Project,
            )),
        )
        .await
        .unwrap();
        let mut second_lesson = lesson(
            &problem,
            &check,
            "Update cargo dependencies",
            LessonVisibility::Project,
        );
        second_lesson.conflicts_with = vec![first.artifact_id.clone()];
        let second = record(
            &store,
            context("project_a", START_MS + 4),
            RecordEvent::Lesson(second_lesson),
        )
        .await
        .unwrap();

        let case = resolve_case(&store, &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert_eq!(case.resolution_state, ExperienceResolutionState::Conflicted);
        let recalled = recall(
            &store,
            "project_a",
            false,
            Some("nelli-gpu"),
            Some("cargo"),
            Some("1.98.0"),
        )
        .await;
        let LessonRecall::Abstain {
            reason: RecallAbstention::Conflict { lesson_ids },
        } = recalled
        else {
            panic!("conflicting lessons must abstain");
        };
        assert_eq!(
            lesson_ids
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
            [first.artifact_id.clone(), second.artifact_id]
                .into_iter()
                .collect()
        );

        record(
            &store,
            context("project_a", START_MS + 5),
            RecordEvent::Correction {
                problem_id: problem.artifact_id.clone(),
                supersedes_id: first.artifact_id,
                replacement: lesson(
                    &problem,
                    &check,
                    "Pin only the dependencies required by the failing package",
                    LessonVisibility::Project,
                ),
            },
        )
        .await
        .unwrap();
        let case = resolve_case(&store, &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert_eq!(case.resolution_state, ExperienceResolutionState::Resolved);
        assert!(case.lesson_conflicts.is_empty());
    }

    #[tokio::test]
    async fn bundle_roundtrip_is_lossless_idempotent_and_never_executes_argv() {
        let source = MemoryStore::new();
        let problem = record_problem(&source, "project_a", START_MS).await;
        let attempt = record_attempt(&source, &problem, None, START_MS + 1).await;
        let sentinel_dir = tempfile::tempdir().unwrap();
        let sentinel = sentinel_dir.path().join("must-not-exist");
        let mut receipt = successful_receipt(&attempt.artifact_id, START_MS + 2);
        receipt.argv = vec!["touch".to_string(), sentinel.to_string_lossy().into_owned()];
        let check = record_check(&source, context("project_a", START_MS + 2), receipt)
            .await
            .unwrap();
        record(
            &source,
            context("project_a", START_MS + 3),
            RecordEvent::Lesson(lesson(
                &problem,
                &check,
                "Do not execute imported commands",
                LessonVisibility::Project,
            )),
        )
        .await
        .unwrap();

        let bundle = export_bundle(
            &source,
            &problem.tenant_id,
            std::slice::from_ref(&problem.artifact_id),
        )
        .await
        .unwrap();
        let encoded = serde_json::to_string(&bundle).unwrap();
        let decoded: ExperienceBundleV1 = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, bundle);

        let destination = MemoryStore::new();
        let first = import_bundle(&destination, &problem.tenant_id, bundle.clone())
            .await
            .unwrap();
        assert_eq!(first.inserted_artifact_ids.len(), bundle.artifacts.len());
        assert!(!sentinel.exists());
        let mut evidence = TaskArtifact::new(
            ArtifactKind::Evidence,
            problem.tenant_id.clone(),
            problem.task_id.clone(),
        );
        evidence.project_id = problem.project_id.clone();
        evidence.summary = Some("General evidence may share the task".to_string());
        destination
            .add_task_artifact(evidence.clone(), build_task_projections_minimal(&evidence))
            .await
            .unwrap();
        let second = import_bundle(&destination, &problem.tenant_id, bundle.clone())
            .await
            .unwrap();
        assert!(second.inserted_artifact_ids.is_empty());
        assert_eq!(second.replayed_artifact_ids.len(), bundle.artifacts.len());
        let reexported = export_bundle(
            &destination,
            &problem.tenant_id,
            std::slice::from_ref(&problem.artifact_id),
        )
        .await
        .unwrap();
        assert_eq!(reexported, bundle);

        let mut missing = bundle.clone();
        missing
            .artifacts
            .retain(|artifact| artifact.artifact_id != check.artifact_id);
        let missing_store = MemoryStore::new();
        assert!(import_bundle(&missing_store, &problem.tenant_id, missing)
            .await
            .unwrap_err()
            .to_string()
            .contains("missing supporting check"));

        let mut promoted = bundle.clone();
        promoted.artifacts[0].promotion_state = PromotionState::Verified;
        let promoted_store = MemoryStore::new();
        assert!(import_bundle(&promoted_store, &problem.tenant_id, promoted)
            .await
            .unwrap_err()
            .to_string()
            .contains("canonical promotion_state"));

        let mut wrong_scope = bundle;
        let attempt = wrong_scope
            .artifacts
            .iter_mut()
            .find(|artifact| artifact.artifact_id == attempt.artifact_id)
            .unwrap();
        attempt.project_id = ProjectId::from("project_b");
        let wrong_scope_store = MemoryStore::new();
        assert!(
            import_bundle(&wrong_scope_store, &problem.tenant_id, wrong_scope)
                .await
                .unwrap_err()
                .to_string()
                .contains("crosses its problem scope")
        );
    }

    #[tokio::test]
    async fn imported_correction_chain_cannot_bypass_stale_head_guard() {
        let base = MemoryStore::new();
        let problem = record_problem(&base, "project_a", START_MS).await;
        let attempt = record_attempt(&base, &problem, None, START_MS + 1).await;
        let check = record_check(
            &base,
            context("project_a", START_MS + 2),
            successful_receipt(&attempt.artifact_id, START_MS + 2),
        )
        .await
        .unwrap();
        let original = record(
            &base,
            context("project_a", START_MS + 3),
            RecordEvent::Lesson(lesson(
                &problem,
                &check,
                "Original guidance",
                LessonVisibility::Project,
            )),
        )
        .await
        .unwrap();
        let base_bundle = export_bundle(
            &base,
            &problem.tenant_id,
            std::slice::from_ref(&problem.artifact_id),
        )
        .await
        .unwrap();

        let local = MemoryStore::new();
        import_bundle(&local, &problem.tenant_id, base_bundle.clone())
            .await
            .unwrap();
        let local_head = record(
            &local,
            context("project_a", START_MS + 10),
            RecordEvent::Correction {
                problem_id: problem.artifact_id.clone(),
                supersedes_id: original.artifact_id.clone(),
                replacement: lesson(
                    &problem,
                    &check,
                    "Current local guidance",
                    LessonVisibility::Project,
                ),
            },
        )
        .await
        .unwrap();

        let remote = MemoryStore::new();
        import_bundle(&remote, &problem.tenant_id, base_bundle)
            .await
            .unwrap();
        let old_remote = record(
            &remote,
            context("project_a", START_MS + 5),
            RecordEvent::Correction {
                problem_id: problem.artifact_id.clone(),
                supersedes_id: original.artifact_id,
                replacement: lesson(
                    &problem,
                    &check,
                    "Older remote guidance",
                    LessonVisibility::Project,
                ),
            },
        )
        .await
        .unwrap();
        record(
            &remote,
            context("project_a", START_MS + 20),
            RecordEvent::Correction {
                problem_id: problem.artifact_id.clone(),
                supersedes_id: old_remote.artifact_id,
                replacement: lesson(
                    &problem,
                    &check,
                    "New remote descendant",
                    LessonVisibility::Project,
                ),
            },
        )
        .await
        .unwrap();
        let remote_bundle = export_bundle(
            &remote,
            &problem.tenant_id,
            std::slice::from_ref(&problem.artifact_id),
        )
        .await
        .unwrap();

        let error = import_bundle(&local, &problem.tenant_id, remote_bundle)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("targets stale ancestor"));
        let case = resolve_case(&local, &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert_eq!(case.current_lessons[0].artifact_id, local_head.artifact_id);
    }

    #[tokio::test]
    async fn recall_abstains_when_only_one_tied_branch_matches() {
        let base = MemoryStore::new();
        let problem = record_problem(&base, "project_a", START_MS).await;
        let attempt = record_attempt(&base, &problem, None, START_MS + 1).await;
        let check = record_check(
            &base,
            context("project_a", START_MS + 2),
            successful_receipt(&attempt.artifact_id, START_MS + 2),
        )
        .await
        .unwrap();
        let original = record(
            &base,
            context("project_a", START_MS + 3),
            RecordEvent::Lesson(lesson(
                &problem,
                &check,
                "Original guidance",
                LessonVisibility::Shared,
            )),
        )
        .await
        .unwrap();
        let base_bundle = export_bundle(
            &base,
            &problem.tenant_id,
            std::slice::from_ref(&problem.artifact_id),
        )
        .await
        .unwrap();

        let mut branch_ids = Vec::new();
        let mut merged = base_bundle.clone();
        for (guidance, symptom_terms) in [
            (
                "Cargo branch",
                vec!["cargo dependency resolution failure".to_string()],
            ),
            ("Python branch", vec!["python syntax error".to_string()]),
        ] {
            let branch_store = MemoryStore::new();
            import_bundle(&branch_store, &problem.tenant_id, base_bundle.clone())
                .await
                .unwrap();
            let mut replacement = lesson(&problem, &check, guidance, LessonVisibility::Shared);
            replacement.symptom_terms = symptom_terms;
            let branch = record(
                &branch_store,
                context("project_a", START_MS + 5),
                RecordEvent::Correction {
                    problem_id: problem.artifact_id.clone(),
                    supersedes_id: original.artifact_id.clone(),
                    replacement,
                },
            )
            .await
            .unwrap();
            branch_ids.push(branch.artifact_id.clone());
            merged.artifacts.push(branch);
        }

        let mut mixed = merged.clone();
        let target = MemoryStore::new();
        import_bundle(&target, &problem.tenant_id, merged)
            .await
            .unwrap();
        let recalled = recall(
            &target,
            "project_a",
            false,
            Some("nelli-gpu"),
            Some("cargo"),
            Some("1.98.0"),
        )
        .await;
        let LessonRecall::Abstain {
            reason: RecallAbstention::Conflict { lesson_ids },
        } = recalled
        else {
            panic!("one matching tied branch must still abstain");
        };
        branch_ids.sort();
        assert_eq!(lesson_ids, branch_ids);

        let mut input = serde_json::to_value(cargo_case("Use the pinned toolchain")).unwrap();
        input.as_object_mut().unwrap().remove("visibility");
        let evolved = evolve_case(
            &target,
            context("project_a", START_MS),
            &problem.artifact_id,
            serde_json::from_value::<memd::experience::EvolveCaseInput>(input).unwrap(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(evolved.superseded_lesson_ids, branch_ids);
        let case = resolve_case(&target, &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert!(case.lesson_conflicts.is_empty());
        assert_eq!(case.current_lessons.len(), 1);
        assert_eq!(case.current_lessons[0].artifact_id, evolved.lesson_id);
        assert!(case.is_shared(), "all tied heads were shared");

        // A demotion on an independent branch must also survive a tie.
        let second = mixed.artifacts.pop().unwrap();
        let first = MemoryStore::new();
        import_bundle(&first, &problem.tenant_id, mixed)
            .await
            .unwrap();
        memd::experience::promote(
            &first,
            context("project_a", START_MS + 6),
            &problem.artifact_id,
            memd::experience::PromotionOptions {
                demote: true,
                reason: Some("withdraw".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut mixed = export_bundle(
            &first,
            &problem.tenant_id,
            std::slice::from_ref(&problem.artifact_id),
        )
        .await
        .unwrap();
        mixed.artifacts.push(second);
        let target = MemoryStore::new();
        import_bundle(&target, &problem.tenant_id, mixed)
            .await
            .unwrap();
        let mut input = serde_json::to_value(cargo_case("Merged fix")).unwrap();
        input.as_object_mut().unwrap().remove("visibility");
        evolve_case(
            &target,
            context("project_a", START_MS),
            &problem.artifact_id,
            serde_json::from_value::<memd::experience::EvolveCaseInput>(input).unwrap(),
            None,
            true,
        )
        .await
        .unwrap();
        assert!(
            !resolve_case(&target, &problem.tenant_id, &problem.artifact_id)
                .await
                .unwrap()
                .is_shared()
        );
    }

    #[tokio::test]
    async fn persistent_import_rejects_global_artifact_and_task_id_collisions() {
        let source = MemoryStore::new();
        let problem = record_problem(&source, "project_a", START_MS).await;
        let bundle = export_bundle(
            &source,
            &problem.tenant_id,
            std::slice::from_ref(&problem.artifact_id),
        )
        .await
        .unwrap();

        let collision_dir = tempfile::tempdir().unwrap();
        let collision_store = open_store(collision_dir.path());
        let mut collision = problem.clone();
        collision.tenant_id = tenant("other_tenant");
        collision.task_id = "other-task".to_string();
        collision_store
            .add_task_artifact(
                collision.clone(),
                build_task_projections_minimal(&collision),
            )
            .await
            .unwrap();
        let error = import_bundle(&collision_store, &problem.tenant_id, bundle.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("artifact_id collision"));

        let task_dir = tempfile::tempdir().unwrap();
        let task_store = open_store(task_dir.path());
        let mut task_collision = problem.clone();
        task_collision.artifact_id = uuid::Uuid::now_v7().to_string();
        task_collision.tenant_id = tenant("other_tenant");
        task_store
            .add_task_artifact(
                task_collision.clone(),
                build_task_projections_minimal(&task_collision),
            )
            .await
            .unwrap();
        let error = import_bundle(&task_store, &problem.tenant_id, bundle)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("task_id collision"));
    }

    #[tokio::test]
    async fn concurrent_attempts_leave_one_valid_causal_head() {
        let store = Arc::new(MemoryStore::new());
        let problem = record_problem(store.as_ref(), "project_a", START_MS).await;
        let first = record_attempt(store.as_ref(), &problem, None, START_MS + 1).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let mut tasks = Vec::new();
        for offset in [2, 3] {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let problem_id = problem.artifact_id.clone();
            let previous_attempt_id = first.artifact_id.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                record(
                    store.as_ref(),
                    context("project_a", START_MS + offset),
                    RecordEvent::Attempt {
                        problem_id,
                        previous_attempt_id: Some(previous_attempt_id),
                        action: format!("Concurrent attempt {offset}"),
                    },
                )
                .await
            }));
        }

        let mut successes = 0;
        let mut rejections = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => successes += 1,
                Err(error) if error.to_string().contains("current attempt") => rejections += 1,
                Err(error) => panic!("unexpected concurrent attempt error: {error}"),
            }
        }
        assert_eq!((successes, rejections), (1, 1));
        let case = resolve_case(store.as_ref(), &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert_eq!(case.events.len(), 3);
    }

    #[tokio::test]
    async fn concurrent_different_imports_never_overwrite_an_artifact() {
        let source = MemoryStore::new();
        let problem = record_problem(&source, "project_a", START_MS).await;
        let first_bundle = export_bundle(
            &source,
            &problem.tenant_id,
            std::slice::from_ref(&problem.artifact_id),
        )
        .await
        .unwrap();
        let mut second_bundle = first_bundle.clone();
        let changed = second_bundle
            .artifacts
            .iter_mut()
            .find(|artifact| artifact.artifact_id == problem.artifact_id)
            .unwrap();
        changed.summary = Some("Different problem payload".to_string());
        let Some(ExperienceEvent::Problem { description, .. }) = &mut changed.experience else {
            panic!("bundle problem artifact lost its event");
        };
        *description = "Different problem payload".to_string();

        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(open_store(directory.path()));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = Vec::new();
        for bundle in [first_bundle.clone(), second_bundle.clone()] {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            let tenant = problem.tenant_id.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                import_bundle(store.as_ref(), &tenant, bundle).await
            }));
        }

        let mut successes = 0;
        let mut collisions = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => successes += 1,
                Err(error) if error.to_string().contains("artifact_id collision") => {
                    collisions += 1
                }
                Err(error) => panic!("unexpected concurrent import error: {error}"),
            }
        }
        assert_eq!((successes, collisions), (1, 1));
        let stored = store
            .get_task_artifact(&problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            stored == first_bundle.artifacts[0] || stored == second_bundle.artifacts[0],
            "one complete incoming artifact must win"
        );
    }

    #[tokio::test]
    async fn memory_store_rejects_direct_experience_overwrite() {
        let store = MemoryStore::new();
        let problem = record_problem(&store, "project_a", START_MS).await;
        let mut replacement = problem.clone();
        replacement.summary = Some("Different problem payload".to_string());
        let Some(ExperienceEvent::Problem { description, .. }) = &mut replacement.experience else {
            panic!("recorded problem lost its event");
        };
        *description = "Different problem payload".to_string();

        let error = store
            .add_task_artifact(
                replacement.clone(),
                build_task_projections_minimal(&replacement),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("artifact_id collision"));
        assert_eq!(
            store
                .get_task_artifact(&problem.tenant_id, &problem.artifact_id)
                .await
                .unwrap(),
            Some(problem)
        );
    }

    #[tokio::test]
    async fn shared_view_keeps_only_shared_lessons_and_checks_that_support_them() {
        let store = MemoryStore::new();
        let problem = record_problem(&store, "project_a", START_MS).await;
        let first = record_attempt(&store, &problem, None, START_MS + 1).await;
        let shared_check = record_check(
            &store,
            context("project_a", START_MS + 2),
            successful_receipt(&first.artifact_id, START_MS + 2),
        )
        .await
        .unwrap();
        let second = record_attempt(
            &store,
            &problem,
            Some(first.artifact_id.clone()),
            START_MS + 3,
        )
        .await;
        let private_check = record_check(
            &store,
            context("project_a", START_MS + 4),
            successful_receipt(&second.artifact_id, START_MS + 4),
        )
        .await
        .unwrap();
        let shared = record(
            &store,
            context("project_a", START_MS + 5),
            RecordEvent::Lesson(lesson(
                &problem,
                &shared_check,
                "Shared guidance for every project",
                LessonVisibility::Shared,
            )),
        )
        .await
        .unwrap();
        let private = record(
            &store,
            context("project_a", START_MS + 6),
            RecordEvent::Lesson(lesson(
                &problem,
                &private_check,
                "PRIVATE guidance for project A only",
                LessonVisibility::Project,
            )),
        )
        .await
        .unwrap();

        let case = resolve_case(&store, &problem.tenant_id, &problem.artifact_id)
            .await
            .unwrap();
        assert_eq!(case.current_lessons.len(), 2);
        assert!(case.is_shared());

        let view = case.clone().shared_view();
        let text = serde_json::to_string(&view).unwrap();
        assert!(text.contains("Shared guidance for every project"));
        assert!(!text.contains("PRIVATE guidance"));
        assert_eq!(view.current_lessons.len(), 1);
        assert_eq!(view.current_lessons[0].artifact_id, shared.artifact_id);
        assert_eq!(view.resolution_state, ExperienceResolutionState::Resolved);
        let kept: Vec<&str> = view
            .events
            .iter()
            .map(|event| event.artifact_id.as_str())
            .collect();
        for id in [
            &problem.artifact_id,
            &first.artifact_id,
            &second.artifact_id,
            &shared_check.artifact_id,
            &shared.artifact_id,
        ] {
            assert!(kept.contains(&id.as_str()), "{id} must stay");
        }
        for id in [&private_check.artifact_id, &private.artifact_id] {
            assert!(!kept.contains(&id.as_str()), "{id} must go");
        }
        assert_eq!(case.events.len(), 7);
    }

    #[tokio::test]
    async fn rows_written_counts_the_rows_of_a_split_lesson() {
        let long_fix = "\u{20ac}".repeat(1000);
        for compact in [true, false] {
            let data = tempfile::tempdir().unwrap();
            let store = open_store(data.path());
            let before = chunk_rows(data.path());

            let note = record_case(
                &store,
                context("project_a", START_MS),
                cargo_case(&long_fix),
                None,
                compact,
            )
            .await
            .unwrap();

            let written = chunk_rows(data.path()) - before;
            assert!(written > 1, "compact {compact}: the lesson must split");
            assert_eq!(note.rows_written, written, "compact {compact}");
            if !compact {
                assert!(written > 5, "compact {compact}");
            }
        }
    }

    #[tokio::test]
    async fn rows_written_of_a_receipt_lesson_is_what_the_store_wrote() {
        let long_fix = "\u{20ac}".repeat(1000);
        for (compact, fix) in [(true, "Pin the lockfile"), (false, long_fix.as_str())] {
            let data = tempfile::tempdir().unwrap();
            let store = open_store(data.path());
            let problem = record_problem(&store, "project_a", START_MS).await;
            let attempt = record_attempt(&store, &problem, None, START_MS + 1).await;
            let check = record_check(
                &store,
                context("project_a", START_MS + 2),
                successful_receipt(&attempt.artifact_id, START_MS + 2),
            )
            .await
            .unwrap();
            let mut case = cargo_case(fix);
            case.check = memd::experience::CaseCheck {
                method: memd::experience::CheckMethod::Executed,
                result: "cargo check passed".to_string(),
                command: None,
                receipt_id: Some(check.artifact_id.clone()),
            };
            let before = chunk_rows(data.path());

            let note = record_case(
                &store,
                context("project_a", START_MS + 10),
                case,
                Some("EXP-70"),
                compact,
            )
            .await
            .unwrap();

            let written = chunk_rows(data.path()) - before;
            assert!(written >= 1);
            assert_eq!(note.rows_written, written, "compact {compact}");
            assert_eq!(note.evidence, LessonEvidence::Executed);
            assert_eq!(note.problem_id, problem.artifact_id);
            if !compact {
                assert!(written > 1, "the long lesson splits");
            }
            let again = record_case(
                &store,
                context("project_a", START_MS + 20),
                cargo_case(fix),
                Some("EXP-70"),
                compact,
            )
            .await
            .unwrap();
            assert!(again.replay);
            assert_eq!(again.rows_written, 0);
            assert_eq!(chunk_rows(data.path()) - before, written);
        }
    }

    #[tokio::test]
    async fn a_compact_case_with_conflicting_lessons_abstains() {
        let data = tempfile::tempdir().unwrap();
        let store = open_store(data.path());
        let note = record_case(
            &store,
            context("project_a", START_MS),
            cargo_case("Pin cargo dependencies"),
            Some("EXP-71"),
            true,
        )
        .await
        .unwrap();
        let mut conflicting = ConditionalLesson {
            problem_id: note.problem_id.clone(),
            supporting_check_id: note.check_id.clone(),
            guidance: "Update cargo dependencies".to_string(),
            symptom_terms: vec![
                "cargo".to_string(),
                "dependency".to_string(),
                "resolution".to_string(),
            ],
            visibility: LessonVisibility::Project,
            evidence: LessonEvidence::Observed,
            ..Default::default()
        };
        let mut offline_fix = conflicting.clone();
        offline_fix.guidance = "Switch toolchains".into();
        conflicting.conflicts_with = vec![note.lesson_id.clone()];
        let second = record(
            &store,
            context("project_a", START_MS + 100),
            RecordEvent::Lesson(conflicting),
        )
        .await
        .unwrap();

        let case = resolve_case(&store, &tenant("experience_test"), &note.problem_id)
            .await
            .unwrap();
        assert_eq!(case.resolution_state, ExperienceResolutionState::Conflicted);
        let LessonRecall::Abstain {
            reason: RecallAbstention::Conflict { lesson_ids },
        } = recall(&store, "project_a", false, None, None, None).await
        else {
            panic!("conflicting lessons must abstain");
        };
        assert_eq!(
            lesson_ids
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
            [note.lesson_id.clone(), second.artifact_id.clone()]
                .into_iter()
                .collect()
        );

        let tenant = tenant("experience_test");
        let old = export_bundle(&store, &tenant, std::slice::from_ref(&note.problem_id))
            .await
            .unwrap();
        let evolved = evolve_case(
            &store,
            context("project_a", START_MS),
            &note.problem_id,
            cargo_case("Use the workspace lockfile"),
            None,
            true,
        )
        .await
        .unwrap();
        let mut expected = [note.lesson_id.clone(), second.artifact_id];
        expected.sort();
        assert_eq!(evolved.superseded_lesson_ids, expected);
        assert_eq!(evolved.rows_written, 1);
        let LessonRecall::Matches { lessons } =
            recall(&store, "project_a", false, None, None, None).await
        else {
            panic!("evolution should clear cached conflicts");
        };
        assert_eq!(lessons.len(), 1);
        assert_eq!(lessons[0].artifact.artifact_id, evolved.lesson_id);
        assert_eq!(lessons[0].shared_id.as_deref(), Some("EXP-71"));
        let bundle = export_bundle(&store, &tenant, std::slice::from_ref(&note.problem_id))
            .await
            .unwrap();
        let replica = MemoryStore::new();
        import_bundle(&replica, &tenant, bundle.clone())
            .await
            .unwrap();
        let restored = resolve_case(&replica, &tenant, &note.problem_id)
            .await
            .unwrap();
        assert_eq!(restored.current_lessons, [lessons[0].artifact.clone()]);
        assert!(restored.lesson_conflicts.is_empty());

        // An offline correction to the second root must not undo the merge.
        let offline = MemoryStore::new();
        import_bundle(&offline, &tenant, old.clone()).await.unwrap();
        record(
            &offline,
            context("project_a", START_MS + 200),
            RecordEvent::Correction {
                problem_id: note.problem_id.clone(),
                supersedes_id: expected[1].clone(),
                replacement: offline_fix.clone(),
            },
        )
        .await
        .unwrap();
        let stale = export_bundle(&offline, &tenant, std::slice::from_ref(&note.problem_id))
            .await
            .unwrap();
        let error = import_bundle(&replica, &tenant, stale).await.unwrap_err();
        assert!(error.to_string().contains("targets stale ancestor"));

        // A later local branch on the first root must not weaken the stale
        // guard for the second one, even after both have seen the merge.
        let local = MemoryStore::new();
        import_bundle(&local, &tenant, old).await.unwrap();
        let correction = |id: &str| RecordEvent::Correction {
            problem_id: note.problem_id.clone(),
            supersedes_id: id.to_owned(),
            replacement: offline_fix.clone(),
        };
        record(
            &local,
            context("project_a", START_MS + 300),
            correction(&note.lesson_id),
        )
        .await
        .unwrap();
        import_bundle(&local, &tenant, bundle).await.unwrap();
        record(
            &local,
            context("project_a", START_MS + 200),
            correction(&evolved.lesson_id),
        )
        .await
        .unwrap();
        record(
            &replica,
            context("project_a", START_MS + 250),
            correction(&evolved.lesson_id),
        )
        .await
        .unwrap();
        let stale = export_bundle(&replica, &tenant, &[note.problem_id])
            .await
            .unwrap();
        let error = import_bundle(&local, &tenant, stale).await.unwrap_err();
        assert!(error.to_string().contains("targets stale ancestor"));
    }

    // Exercise keyed writes through the operation interface on an in-memory store.
    async fn keyed_write(
        store: &MemoryStore,
        operation: &str,
        arguments: &serde_json::Value,
    ) -> memd::error::Result<serde_json::Value> {
        use memd::cli::{run_cli, CliCommand, WarmMode};

        let output = tempfile::NamedTempFile::new().unwrap();
        let command = CliCommand::Call {
            tool: operation.into(),
            json: Some(arguments.to_string()),
            input: None,
            output: Some(output.path().into()),
            warm: WarmMode::Off,
        };
        Box::pin(run_cli(store, None, command)).await?;
        Ok(serde_json::from_reader(output.as_file()).unwrap())
    }

    #[tokio::test]
    async fn event_id_note_requires_the_original_payload() {
        check_event_id_payload("experience.note").await;
    }

    #[tokio::test]
    async fn event_id_evolve_requires_the_original_payload() {
        check_event_id_payload("experience.evolve").await;
    }

    #[tokio::test]
    async fn event_id_note_checks_all_imported_cases_with_the_key() {
        use memd::experience::LessonWrite;
        use serde_json::json;

        let source = MemoryStore::new();
        let target = MemoryStore::new();
        let ctx = context("project_a", START_MS);
        // Two independent writers can export different cases with the same
        // project key. Neither should win because of artifact sort order.
        let note = |fix: &str| record_case(&source, ctx.clone(), cargo_case(fix), None, true);
        let first = note("Use a mirror").await.unwrap();
        let second = note("Pin the registry").await.unwrap();
        let ids = [first.problem_id, second.problem_id];
        let mut bundle = export_bundle(&source, &ctx.tenant_id, &ids).await.unwrap();
        for artifact in &mut bundle.artifacts {
            // A stored key without a case fingerprint.
            if matches!(artifact.experience, Some(ExperienceEvent::Lesson(_))) {
                artifact.lesson_write = Some(LessonWrite::Note("imported".into()));
            }
        }
        import_bundle(&target, &ctx.tenant_id, bundle)
            .await
            .unwrap();
        let mut request = json!({
            "tenant_id": ctx.tenant_id, "project_id": ctx.project_id,
            "event_id": "imported",
        });
        for fix in ["Use a mirror", "Pin the registry"] {
            request["case"] = json!(cargo_case(fix));
            let error = keyed_write(&target, "experience.note", &request)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("conflicting event_id replay"));
        }
        retire_case(&target, ctx, &ids[0], "obsolete".into(), None)
            .await
            .unwrap();
        let active = keyed_write(&target, "experience.note", &request)
            .await
            .unwrap();
        assert_eq!(active["replay"], true);
        assert_eq!(active["lesson_id"], second.lesson_id);
    }

    async fn check_event_id_payload(operation: &str) {
        use serde_json::json;

        let store = MemoryStore::new();
        let ctx = context("project_a", START_MS);
        let mut request = json!({
            "tenant_id": ctx.tenant_id, "project_id": ctx.project_id,
            "event_id": "write-1", "shared_id": "EXP-10",
            "case": cargo_case("Use a mirror"),
        });
        if operation == "experience.evolve" {
            let root = record_case(&store, ctx.clone(), cargo_case("Try again"), None, true)
                .await
                .unwrap();
            request["problem_id"] = json!(root.problem_id);
            // The replacement can restate the problem and repeat old failures.
            request["case"]["problem"] = json!("The registry is offline");
            request["case"]["failed"] = json!(["retry the build", "clear cache"]);
        }
        let first = keyed_write(&store, operation, &request).await.unwrap();
        let problem = first["problem_id"].as_str().unwrap();
        let before = resolve_case(&store, &ctx.tenant_id, problem).await.unwrap();
        request["compact"] = json!(true);
        let retry = keyed_write(&store, operation, &request).await.unwrap();
        assert_eq!(retry["lesson_id"], first["lesson_id"]);
        assert_eq!(retry["replay"], true);
        assert_eq!(retry["rows_written"], 0);

        for (path, value) in [
            ("/case/fix", json!("Pin the registry")),
            ("/case/problem", json!("Another problem")),
            ("/case/symptoms", json!(["offline"])),
            ("/case/check/result", json!("A second build passed")),
            ("/case/check/method", json!("executed")),
            ("/case/applies_when", json!({"tool": "cargo"})),
            ("/case/visibility", json!("project")),
            ("/case/failed", json!([])),
            ("/case/evidence", json!(["build.log"])),
            ("/shared_id", json!("EXP-11")),
        ] {
            let mut changed = request.clone();
            *changed.pointer_mut(path).unwrap() = value;
            let error = keyed_write(&store, operation, &changed).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("validation error: conflicting event_id replay"),
                "{operation} {path}: {error}"
            );
        }
        let after = resolve_case(&store, &ctx.tenant_id, problem).await.unwrap();
        assert_eq!(before.events, after.events);
    }

    #[tokio::test]
    async fn evolve_appends_only_new_failures_and_a_checked_fix_after_the_last_event() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let ctx = context("project_a", START_MS);
        let mut case = cargo_case("Use a mirror");
        case.failed.push("retry the build".into());
        let note = record_case(&store, ctx.clone(), case.clone(), None, true)
            .await
            .unwrap();
        let find = || recall(&store, "project_a", false, None, None, None);
        let LessonRecall::Matches { lessons } = find().await else {
            panic!("missing original")
        };
        assert_eq!(lessons[0].failed_attempts, ["retry the build"]);
        case.failed
            .extend([case.fix, "clear cache".into(), "clear cache".into()]);
        case.fix = "Pin the registry".into();
        case.check.method = CheckMethod::Executed;
        let updated = evolve_case(
            &store,
            ctx.clone(),
            &note.problem_id,
            case,
            Some("EXP-90"),
            false,
        )
        .await
        .unwrap();
        assert_eq!(updated.evidence, LessonEvidence::Observed);
        assert_eq!(updated.superseded_lesson_ids, [note.lesson_id]);
        let LessonRecall::Matches { lessons } = find().await else {
            panic!("missing replacement")
        };
        assert_eq!(lessons.len(), 1);
        assert_eq!(lessons[0].artifact.artifact_id, updated.lesson_id);
        assert_eq!(
            lessons[0].failed_attempts,
            ["retry the build", "Use a mirror", "clear cache"]
        );
        let history = resolve_case(&store, &ctx.tenant_id, &note.problem_id)
            .await
            .unwrap();
        assert!(history
            .events
            .windows(2)
            .all(|pair| pair[0].timestamp_observed < pair[1].timestamp_observed));
        let mut later = cargo_case("Use the new registry");
        later.failed = (1..=7).map(|i| format!("try mirror {i}")).collect();
        evolve_case(&store, ctx, &note.problem_id, later, None, true)
            .await
            .unwrap();
        let LessonRecall::Matches { lessons } = find().await else {
            panic!("missing second replacement")
        };
        assert_eq!(
            lessons[0].failed_attempts,
            [
                "clear cache",
                "try mirror 1",
                "try mirror 2",
                "try mirror 3",
                "try mirror 4",
                "try mirror 5",
                "try mirror 6",
                "try mirror 7",
            ]
        );
        assert_eq!(lessons[0].shared_id.as_deref(), Some("EXP-90"));
        assert_eq!(updated.appended_attempt_ids.len(), 3);
        assert_eq!(updated.rows_written, 5);
    }

    #[tokio::test]
    async fn evolve_keeps_working_fixes_out_of_avoid_until_they_explicitly_fail() {
        let store = MemoryStore::new();
        let ctx = context("project_a", START_MS);
        let original = cargo_case("Use a mirror");
        let note = record_case(&store, ctx.clone(), original.clone(), None, true)
            .await
            .unwrap();
        let find = || recall(&store, "project_a", false, None, None, None);
        let mut improved = cargo_case("Use the local mirror");
        evolve_case(
            &store,
            ctx.clone(),
            &note.problem_id,
            improved.clone(),
            None,
            true,
        )
        .await
        .unwrap();
        let LessonRecall::Matches { lessons } = find().await else {
            panic!("missing refinement")
        };
        assert_eq!(lessons[0].failed_attempts, ["retry the build"]);

        improved.failed.push(original.fix);
        let changed = evolve_case(&store, ctx, &note.problem_id, improved, None, true)
            .await
            .unwrap();
        assert_eq!(changed.appended_attempt_ids.len(), 2);
        let LessonRecall::Matches { lessons } = find().await else {
            panic!("missing update")
        };
        assert_eq!(
            lessons[0].failed_attempts,
            ["retry the build", "Use a mirror"]
        );
    }

    #[tokio::test]
    async fn evolve_rejects_another_projects_shared_id_before_writing() {
        let store = MemoryStore::new();
        record_case(
            &store,
            context("project_b", START_MS),
            cargo_case("Use a mirror"),
            Some("EXP-7"),
            true,
        )
        .await
        .unwrap();
        let ctx = context("project_a", START_MS);
        let local = record_case(
            &store,
            ctx.clone(),
            cargo_case("Pin dependencies"),
            None,
            true,
        )
        .await
        .unwrap();
        let before = resolve_case(&store, &ctx.tenant_id, &local.problem_id)
            .await
            .unwrap();
        let err = evolve_case(
            &store,
            ctx.clone(),
            &local.problem_id,
            cargo_case("New guidance"),
            Some("EXP-7"),
            false,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("EXP-7") && err.to_string().contains("another problem"),
            "{err}"
        );
        assert_eq!(
            resolve_case(&store, &ctx.tenant_id, &local.problem_id)
                .await
                .unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn evolve_rejects_changing_the_cases_shared_id_before_writing() {
        let store = MemoryStore::new();
        let ctx = context("project_a", START_MS);
        let note = record_case(
            &store,
            ctx.clone(),
            cargo_case("Use a mirror"),
            Some("EXP-7"),
            true,
        )
        .await
        .unwrap();
        let before = resolve_case(&store, &ctx.tenant_id, &note.problem_id)
            .await
            .unwrap();
        let err = evolve_case(
            &store,
            ctx.clone(),
            &note.problem_id,
            cargo_case("New guidance"),
            Some("EXP-8"),
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("EXP-7") && err.to_string().contains("EXP-8"),
            "{err}"
        );
        assert_eq!(
            resolve_case(&store, &ctx.tenant_id, &note.problem_id)
                .await
                .unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn executed_evidence_breaks_a_tie_even_without_outcomes() {
        let store = MemoryStore::new();
        let problem = record_problem(&store, "project_a", START_MS).await;
        let attempt = record_attempt(&store, &problem, None, START_MS + 1).await;
        let receipt = record_check(
            &store,
            context("project_a", START_MS + 2),
            successful_receipt(&attempt.artifact_id, START_MS + 2),
        )
        .await
        .unwrap();
        let mut executed = cargo_case("Pin packages");
        executed.check.method = CheckMethod::Executed;
        executed.check.receipt_id = Some(receipt.artifact_id);
        let first = record_case(
            &store,
            context("project_a", START_MS + 4),
            executed,
            None,
            true,
        )
        .await
        .unwrap();
        record_case(
            &store,
            context("project_a", START_MS + 100),
            cargo_case("Use a mirror"),
            None,
            true,
        )
        .await
        .unwrap();
        let LessonRecall::Matches { lessons } =
            recall(&store, "project_a", false, None, None, None).await
        else {
            panic!("missing lessons");
        };
        assert_eq!(lessons.len(), 2);
        assert_eq!(lessons[0].lexical_score, lessons[1].lexical_score);
        assert_eq!(lessons[0].semantic_score, lessons[1].semantic_score);
        assert_eq!(lessons[0].artifact.artifact_id, first.lesson_id);
    }

    #[tokio::test]
    async fn rechecking_the_same_fix_does_not_recommend_avoiding_it() {
        let store = MemoryStore::new();
        let ctx = context("project_a", START_MS);
        let mut case = cargo_case("Use a mirror");
        let note = record_case(&store, ctx.clone(), case.clone(), None, true)
            .await
            .unwrap();
        case.symptoms.push("network timeout".into());
        evolve_case(&store, ctx, &note.problem_id, case, None, true)
            .await
            .unwrap();
        let LessonRecall::Matches { lessons } =
            recall(&store, "project_a", false, None, None, None).await
        else {
            panic!("missing replacement");
        };
        assert_eq!(lessons[0].failed_attempts, ["retry the build"]);
    }

    #[tokio::test]
    async fn evolve_requires_a_passing_receipt_from_this_problem_before_writing() {
        let store = MemoryStore::new();
        let ctx = context("project_a", START_MS);
        let note = record_case(&store, ctx.clone(), cargo_case("Use a mirror"), None, true)
            .await
            .unwrap();
        let other = record_case(
            &store,
            ctx.clone(),
            cargo_case("Pin the registry"),
            None,
            true,
        )
        .await
        .unwrap();
        let receipt = |id: &str, exit| {
            let mut receipt = successful_receipt(id, START_MS + 20);
            receipt.exit_code = Some(exit);
            record_check(&store, context("project_a", START_MS + 20), receipt)
        };
        let foreign = receipt(&other.attempt_ids[1], 0).await.unwrap();
        let failed = receipt(&note.attempt_ids[1], 1).await.unwrap();
        let passed = receipt(&note.attempt_ids[1], 0).await.unwrap();
        let mut update = cargo_case("Use the verified mirror");
        update.failed = vec!["try an unpinned mirror".into()];
        update.check.method = CheckMethod::Executed;
        let before = resolve_case(&store, &ctx.tenant_id, &note.problem_id)
            .await
            .unwrap();
        for id in [foreign.artifact_id, failed.artifact_id, note.check_id] {
            update.check.receipt_id = Some(id);
            assert!(evolve_case(
                &store,
                ctx.clone(),
                &note.problem_id,
                update.clone(),
                None,
                false
            )
            .await
            .is_err());
        }
        assert_eq!(
            resolve_case(&store, &ctx.tenant_id, &note.problem_id)
                .await
                .unwrap(),
            before
        );
        update.check.receipt_id = Some(passed.artifact_id.clone());
        let evolved = evolve_case(
            &store,
            ctx.clone(),
            &note.problem_id,
            update.clone(),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(evolved.check_id, passed.artifact_id);
        assert_eq!(evolved.appended_attempt_ids.len(), 1);
        assert_eq!(evolved.rows_written, 2);
        assert_eq!(evolved.evidence, LessonEvidence::Executed);
        // A different caller's evidence URI does not change the submitted lesson.
        let mut next = ctx;
        next.provenance.uri = Some("file:///other-run".into());
        let retry = evolve_case(&store, next, &note.problem_id, update, None, false)
            .await
            .unwrap();
        assert!(retry.replay);
        assert_eq!(retry.lesson_id, evolved.lesson_id);
        assert_eq!(retry.rows_written, 0);
        let mut legacy = serde_json::to_value(&evolved).unwrap();
        legacy.as_object_mut().unwrap().remove("replay");
        assert_eq!(
            serde_json::from_value::<memd::experience::EvolveOutcome>(legacy).unwrap(),
            evolved
        );
        let LessonRecall::Matches { lessons } =
            recall(&store, "project_a", false, None, None, None).await
        else {
            panic!("missing executed lesson");
        };
        let hit = lessons
            .iter()
            .find(|item| item.artifact.artifact_id == evolved.lesson_id)
            .unwrap();
        assert_eq!(hit.evidence, LessonEvidence::Executed);
        assert_eq!(
            hit.failed_attempts,
            ["retry the build", "try an unpinned mirror"]
        );
    }

    #[tokio::test]
    async fn evolving_a_shared_case_requires_ownership_and_an_active_problem() {
        let store = MemoryStore::new();
        let ctx = context("project_a", START_MS);
        let note = record_case(&store, ctx.clone(), cargo_case("Use a mirror"), None, true)
            .await
            .unwrap();
        let update = cargo_case("Change registry");
        let id = &note.problem_id;
        let error = evolve_case(
            &store,
            context("project_b", START_MS),
            id,
            update.clone(),
            None,
            true,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("project scope mismatch"));
        retire_case(&store, ctx.clone(), id, "obsolete".into(), None)
            .await
            .unwrap();
        let error = evolve_case(&store, ctx.clone(), id, update, None, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("retired"));
        let case = resolve_case(&store, &ctx.tenant_id, id).await.unwrap();
        assert_eq!(case.events.len(), 6);
        assert_eq!(case.current_lessons[0].artifact_id, note.lesson_id);
    }

    async fn record_problem<S: Store>(store: &S, project: &str, time: i64) -> TaskArtifact {
        record(
            store,
            context(project, time),
            RecordEvent::Problem {
                description: "Cargo resolution fails on the build host".to_string(),
                symptom_terms: vec!["cargo dependency resolution".to_string()],
            },
        )
        .await
        .unwrap()
    }

    async fn record_attempt<S: Store>(
        store: &S,
        problem: &TaskArtifact,
        previous_attempt_id: Option<String>,
        time: i64,
    ) -> TaskArtifact {
        record(
            store,
            context(problem.project_id.as_option().unwrap(), time),
            RecordEvent::Attempt {
                problem_id: problem.artifact_id.clone(),
                previous_attempt_id,
                action: "Regenerate the dependency lockfile".to_string(),
            },
        )
        .await
        .unwrap()
    }

    fn lesson(
        problem: &TaskArtifact,
        check: &TaskArtifact,
        guidance: &str,
        visibility: LessonVisibility,
    ) -> ConditionalLesson {
        ConditionalLesson {
            problem_id: problem.artifact_id.clone(),
            supporting_check_id: check.artifact_id.clone(),
            guidance: guidance.to_string(),
            symptom_terms: vec!["cargo dependency resolution".to_string()],
            applicability: LessonApplicability {
                machine: Some("nelli-gpu".to_string()),
                tool: Some("cargo".to_string()),
                version: Some("1.98.0".to_string()),
            },
            visibility,
            ..Default::default()
        }
    }

    fn successful_receipt(attempt_id: &str, time: i64) -> CheckReceipt {
        CheckReceipt {
            attempt_id: attempt_id.to_string(),
            cwd: "/tmp/project".to_string(),
            argv: vec!["cargo".to_string(), "check".to_string()],
            started_at_ms: time,
            finished_at_ms: time + 1,
            timed_out: false,
            exit_code: Some(0),
            stdout_sha256: Some("a".repeat(64)),
            stderr_sha256: Some("b".repeat(64)),
            source_before: Some(fingerprint("c")),
            source_after: Some(fingerprint("c")),
            execution: ExecutionContext {
                origin_host: Some("nelli-gpu".to_string()),
                cwd: Some("/tmp/project".to_string()),
                observed_at_ms: time,
                ..Default::default()
            },
        }
    }

    fn fingerprint(character: &str) -> SourceFingerprint {
        SourceFingerprint {
            sha256: character.repeat(64),
            coverage: SourceFingerprintCoverage::TrackedRepository,
        }
    }

    async fn recall<S: Store>(
        store: &S,
        project: &str,
        include_shared: bool,
        machine: Option<&str>,
        tool: Option<&str>,
        version: Option<&str>,
    ) -> LessonRecall {
        retrieve_lessons(
            store,
            LessonQuery {
                tenant_id: tenant("experience_test"),
                project_id: ProjectId::from(project),
                symptom: "cargo dependency resolution failure".to_string(),
                machine: machine.map(str::to_string),
                tool: tool.map(str::to_string),
                version: version.map(str::to_string),
                include_shared,
                limit: 5,
                strict: true,
                include_retired: false,
                exclude_failing: false,
                prefer_machine: None,
            },
        )
        .await
        .unwrap()
    }

    fn context(project: &str, time: i64) -> ExperienceContext {
        ExperienceContext {
            tenant_id: tenant("experience_test"),
            project_id: ProjectId::from(project),
            agent_id: Some("integration-test".to_string()),
            session_id: Some("session-1".to_string()),
            observed_at_ms: Some(time),
            provenance: Default::default(),
        }
    }

    fn tenant(value: &str) -> TenantId {
        TenantId::new(value).unwrap()
    }

    fn cargo_case(fix: &str) -> CaseFile {
        CaseFile::parse(
            serde_json::json!({
                "problem": "Cargo resolution fails on the build host",
                "symptoms": ["cargo", "dependency", "resolution"],
                "failed": ["retry the build"],
                "fix": fix,
                "check": {"method": "observed", "result": "cargo check passed"},
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap()
    }
}

mod reuse {
    use memd::experience::{
        export_bundle, import_bundle, recent_host_lessons, recent_host_lessons_at, record_case,
        record_cases_jsonl, record_outcome, reflect, resolve_case, retire_case, retrieve_lessons,
        CaseFile, ExperienceCase, ExperienceContext, ExperienceEvent, ExperienceOutcomeKind,
        LessonQuery, LessonRecall, NoteOutcome, OutcomeCounts, RecallAbstention, ReflectQuery,
        SEMANTIC_MIN_SCORE,
    };
    use memd::store::persistent::{PersistentStore, PersistentStoreConfig};
    use memd::store::{ExternalMutationOutcome, MemoryStore, Store};
    use memd::task_memory::TaskSearchFilters;
    use memd::types::{ProjectId, TenantId};
    use serde_json::{json, Value};

    use super::{chunk_rows, open_store};

    const TENANT: &str = "reuse_test";
    const START_MS: i64 = 1_800_000_000_000;

    fn tenant() -> TenantId {
        TenantId::new(TENANT).unwrap()
    }

    fn context(project: &str, time: i64) -> ExperienceContext {
        ExperienceContext {
            tenant_id: tenant(),
            project_id: ProjectId::from(project),
            agent_id: Some("integration-test".to_string()),
            session_id: None,
            observed_at_ms: Some(time),
            provenance: Default::default(),
        }
    }

    fn case_json(problem: &str, symptoms: &[&str], fix: &str, applies_when: Value) -> Value {
        json!({
            "problem": problem,
            "symptoms": symptoms,
            "fix": fix,
            "check": {"method": "observed", "result": "the job ran"},
            "applies_when": applies_when,
        })
    }

    async fn note<S: Store>(
        store: &S,
        project: &str,
        time: i64,
        case: Value,
        shared_id: Option<&str>,
    ) -> NoteOutcome {
        let case = CaseFile::parse(case.to_string().as_bytes()).unwrap();
        record_case(store, context(project, time), case, shared_id, false)
            .await
            .unwrap()
    }

    async fn quota_case<S: Store>(
        store: &S,
        project: &str,
        time: i64,
        applies: Value,
    ) -> NoteOutcome {
        note(
            store,
            project,
            time,
            case_json(
                "sbatch rejects the job on the login node",
                &["sbatch", "quota", "exceeded"],
                "Request the debug partition before the batch partition.",
                applies,
            ),
            None,
        )
        .await
    }

    fn query(project: &str, symptom: &str) -> LessonQuery {
        LessonQuery {
            tenant_id: tenant(),
            project_id: ProjectId::from(project),
            symptom: symptom.to_string(),
            machine: None,
            tool: None,
            version: None,
            include_shared: true,
            limit: 5,
            strict: false,
            include_retired: false,
            exclude_failing: false,
            prefer_machine: None,
        }
    }

    async fn lessons<S: Store>(store: &S, query: LessonQuery) -> Vec<Value> {
        match retrieve_lessons(store, query).await.unwrap() {
            LessonRecall::Matches { lessons } => lessons
                .into_iter()
                .map(|lesson| serde_json::to_value(lesson).unwrap())
                .collect(),
            LessonRecall::Abstain { reason } => panic!("recall abstained: {reason:?}"),
        }
    }

    async fn abstention<S: Store>(store: &S, query: LessonQuery) -> RecallAbstention {
        match retrieve_lessons(store, query).await.unwrap() {
            LessonRecall::Abstain { reason } => reason,
            LessonRecall::Matches { lessons } => {
                panic!("recall returned {} lessons", lessons.len())
            }
        }
    }

    fn unverified(lesson: &Value) -> Vec<&str> {
        lesson["unverified_conditions"]
            .as_array()
            .map(|fields| fields.iter().map(|field| field.as_str().unwrap()).collect())
            .unwrap_or_default()
    }

    async fn outcome<S: Store>(store: &S, project: &str, problem_id: &str, kind: &str) -> Value {
        let kind: ExperienceOutcomeKind = serde_json::from_value(json!(kind)).unwrap();
        let recorded = record_outcome(store, context(project, START_MS), problem_id, kind, None)
            .await
            .unwrap();
        serde_json::to_value(recorded).unwrap()
    }

    async fn task_count<S: Store>(store: &S) -> usize {
        store.list_tasks(&tenant(), None, 1000).await.unwrap().len()
    }

    fn envelope(shared_id: &str, fix: &str, extra: Value) -> String {
        let mut line = json!({
            "case": case_json(
                &format!("problem of {shared_id}"),
                &["sbatch", shared_id],
                fix,
                json!({"machine": "dori"}),
            ),
            "shared_id": shared_id,
        });
        for (key, value) in extra.as_object().unwrap() {
            line[key] = value.clone();
        }
        line.to_string()
    }

    async fn ingest<S: Store>(store: &S, project: &str, lines: &[String]) -> Value {
        let report = record_cases_jsonl(store, context(project, START_MS), &lines.join("\n"), true)
            .await
            .unwrap();
        serde_json::to_value(report).unwrap()
    }

    #[tokio::test]
    async fn a_condition_the_query_leaves_out_is_a_caveat_and_strict_abstains() {
        let store = MemoryStore::new();
        let stored = quota_case(
            &store,
            "project_a",
            START_MS,
            json!({"machine": "dori:ln009", "tool": "slurm", "version": "24.05"}),
        )
        .await;

        let found = lessons(&store, query("project_b", "sbatch quota exceeded")).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["artifact"]["artifact_id"], stored.lesson_id);
        assert_eq!(unverified(&found[0]), ["machine", "tool", "version"]);

        let mut exact = query("project_b", "sbatch quota exceeded");
        exact.machine = Some("dori:ln009".to_string());
        exact.tool = Some("slurm".to_string());
        exact.version = Some("24.05".to_string());
        let found = lessons(&store, exact.clone()).await;
        assert!(found[0].get("unverified_conditions").is_none(), "{found:?}");

        for strict in [false, true] {
            let mut other_tool = exact.clone();
            other_tool.tool = Some("pbs".to_string());
            other_tool.strict = strict;
            assert_eq!(
                abstention(&store, other_tool).await,
                RecallAbstention::NoMatch
            );
        }

        let mut strict = query("project_b", "sbatch quota exceeded");
        strict.strict = true;
        assert_eq!(
            abstention(&store, strict).await,
            RecallAbstention::UnknownRequiredCondition {
                fields: vec![
                    "machine".to_string(),
                    "tool".to_string(),
                    "version".to_string()
                ]
            }
        );
    }

    #[tokio::test]
    async fn the_calling_machine_ranks_lessons_and_never_hides_one() {
        let store = MemoryStore::new();
        let remote = quota_case(
            &store,
            "project_a",
            START_MS,
            json!({"machine": "dori:ln009"}),
        )
        .await;
        let local = note(
            &store,
            "project_a",
            START_MS + 100,
            case_json(
                "sbatch rejects the job on the workstation",
                &["sbatch", "quota", "exceeded"],
                "Lower the memory request below the workstation limit.",
                json!({"machine": "nelli-gpu"}),
            ),
            None,
        )
        .await;

        let mut on_host = query("project_b", "sbatch quota exceeded");
        on_host.prefer_machine = Some("nelli-gpu".to_string());
        let found = lessons(&store, on_host.clone()).await;
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0]["artifact"]["artifact_id"], local.lesson_id);
        assert!(found[0].get("unverified_conditions").is_none());
        assert_eq!(found[1]["artifact"]["artifact_id"], remote.lesson_id);
        assert_eq!(unverified(&found[1]), ["machine"]);

        let mut on_node = query("project_b", "sbatch quota exceeded");
        on_node.prefer_machine = Some("ln009.dori.example.org".to_string());
        let found = lessons(&store, on_node).await;
        assert_eq!(found[0]["artifact"]["artifact_id"], remote.lesson_id);
        assert!(found[0].get("unverified_conditions").is_none());

        on_host.strict = true;
        let found = lessons(&store, on_host).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["artifact"]["artifact_id"], local.lesson_id);

        let mut explicit = query("project_b", "sbatch quota exceeded");
        explicit.machine = Some("fw13".to_string());
        assert_eq!(
            abstention(&store, explicit).await,
            RecallAbstention::NoMatch
        );
    }

    #[tokio::test]
    async fn confirmed_tool_and_version_rank_before_relevance_and_reuse_breaks_ties() {
        let store = MemoryStore::new();
        let unconfirmed = quota_case(&store, "project_a", START_MS, json!({"tool": "slurm"})).await;
        let confirmed = note(
            &store,
            "project_a",
            START_MS + 100,
            case_json(
                "disk quota on scratch",
                &["quota"],
                "Clear the scratch directory.",
                json!({}),
            ),
            None,
        )
        .await;
        let found = lessons(&store, query("project_a", "sbatch quota exceeded")).await;
        assert_eq!(found[0]["artifact"]["artifact_id"], confirmed.lesson_id);
        assert_eq!(found[0]["lexical_score"], 2);
        assert_eq!(found[1]["artifact"]["artifact_id"], unconfirmed.lesson_id);
        assert_eq!(found[1]["lexical_score"], 6);

        let older = note(
            &store,
            "project_a",
            START_MS + 200,
            case_json("conda solver stalls", &["conda"], "Use mamba.", json!({})),
            None,
        )
        .await;
        let newer = note(
            &store,
            "project_a",
            START_MS + 300,
            case_json("conda env is broken", &["conda"], "Recreate it.", json!({})),
            None,
        )
        .await;
        let order = |found: Vec<Value>| {
            found
                .iter()
                .map(|lesson| {
                    lesson["artifact"]["artifact_id"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        let conda = query("project_a", "conda");
        assert_eq!(
            order(lessons(&store, conda.clone()).await),
            [newer.lesson_id.clone(), older.lesson_id.clone()]
        );
        outcome(&store, "project_a", &older.problem_id, "helped").await;
        assert_eq!(
            order(lessons(&store, conda.clone()).await),
            [older.lesson_id.clone(), newer.lesson_id.clone()]
        );
        outcome(&store, "project_a", &older.problem_id, "failed").await;
        assert_eq!(
            order(lessons(&store, conda).await),
            [newer.lesson_id, older.lesson_id]
        );
    }

    #[tokio::test]
    async fn reuse_changes_ranking_without_changing_match_scores_or_admission() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersistentStore::open(PersistentStoreConfig {
            data_dir: dir.path().into(),
            enable_dense_search: false,
            enable_hybrid_search: true,
            hybrid_config: Some(memd::store::HybridConfig {
                dense_k: 0,
                enable_sparse: true,
                enable_rerank: false,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        for fix in [
            "Retry.",
            "Try another partition.",
            "Request more memory.",
            "Retry sbatch.",
        ] {
            note(
                &store,
                "project_a",
                START_MS,
                case_json("Submission failed", &["sbatch"], fix, json!({})),
                None,
            )
            .await;
        }
        let search = query("project_a", "sbatch");
        let before = lessons(&store, search.clone()).await;
        assert_eq!(before[0]["lexical_score"], 3);
        assert_eq!(before[1]["lexical_score"], 2);
        assert_eq!(before[3]["lexical_score"], 2);
        let gap = before[1]["semantic_score"].as_f64().unwrap()
            - before[3]["semantic_score"].as_f64().unwrap();
        assert!(gap > 0.0 && gap < 0.01);
        for (index, result, count) in [(0, "failed", 4), (1, "failed", 3), (3, "helped", 3)] {
            let id = before[index]["artifact"]["experience"]["problem_id"]
                .as_str()
                .unwrap();
            for _ in 0..count {
                outcome(&store, "project_a", id, result).await;
            }
        }
        let found = lessons(&store, search).await;
        assert_eq!(found.len(), 4);
        for (position, original) in [3, 2, 0, 1].into_iter().enumerate() {
            for key in ["artifact", "lexical_score", "semantic_score"] {
                assert_eq!(
                    found[position][key], before[original][key],
                    "{position} {key}"
                );
            }
        }
        assert_eq!(
            abstention(&store, query("project_a", "kernel panic")).await,
            RecallAbstention::NoMatch
        );
    }

    #[tokio::test]
    async fn extreme_synced_counts_stay_bounded_and_never_admit_unrelated_guidance() {
        let store = MemoryStore::new();
        let lines = [
            envelope(
                "neutral",
                "Change sbatch options",
                json!({"outcomes":{"helped":2,"failed":1}}),
            ),
            envelope(
                "positive",
                "Change partition",
                json!({"outcomes":{"helped":u64::MAX}}),
            ),
            envelope(
                "negative",
                "Retry sbatch",
                json!({"outcomes":{"failed":u64::MAX}}),
            ),
        ];
        assert_eq!(ingest(&store, "project_a", &lines).await["created"], 3);
        let mut search = query("project_a", "sbatch");
        let found = lessons(&store, search.clone()).await;
        assert_eq!(found[0]["shared_id"], "neutral");
        assert_eq!(found[1]["shared_id"], "positive");
        assert_eq!(found[2]["shared_id"], "negative");
        search.exclude_failing = true;
        assert_eq!(lessons(&store, search).await, found[..2]);
        assert_eq!(
            abstention(&store, query("project_a", "kernel panic")).await,
            RecallAbstention::NoMatch
        );
    }

    #[tokio::test]
    async fn guidance_words_match_with_half_the_weight_of_symptom_words() {
        let store = MemoryStore::new();
        quota_case(&store, "project_a", START_MS, json!({})).await;
        let found = lessons(&store, query("project_a", "partition")).await;
        assert_eq!(found[0]["lexical_score"], 1);
        let found = lessons(&store, query("project_a", "quota partition")).await;
        assert_eq!(found[0]["lexical_score"], 3);
    }

    #[tokio::test]
    async fn a_store_score_above_the_threshold_matches_without_a_shared_word() {
        let dir = tempfile::tempdir().unwrap();
        let persistent = open_store(dir.path());
        let memory = MemoryStore::new();
        quota_case(&memory, "project_a", START_MS, json!({})).await;
        quota_case(&persistent, "project_a", START_MS, json!({})).await;

        for found in [
            lessons(&memory, query("project_a", "experience_lesson")).await,
            lessons(&persistent, query("project_a", "experience_lesson")).await,
        ] {
            assert_eq!(found.len(), 1);
            assert_eq!(found[0]["lexical_score"], 0);
            let score = found[0]["semantic_score"].as_f64().unwrap() as f32;
            assert!(score >= SEMANTIC_MIN_SCORE, "{score}");
        }
        assert_eq!(
            abstention(&memory, query("project_a", "kernel panic")).await,
            RecallAbstention::NoMatch
        );
    }

    #[tokio::test]
    async fn recall_tracks_new_outcomes_and_retirement_across_open_stores() {
        let dir = tempfile::tempdir().unwrap();
        let writer = open_store(dir.path());
        let stored = quota_case(&writer, "project_a", START_MS, json!({})).await;
        let reader = PersistentStore::open(PersistentStoreConfig {
            data_dir: dir.path().to_path_buf(),
            read_only: true,
            enable_dense_search: false,
            enable_hybrid_search: false,
            ..Default::default()
        })
        .unwrap();
        let q = query("project_a", "quota partition");
        for store in [&writer, &reader] {
            let found = lessons(store, q.clone()).await;
            assert_eq!(found[0]["lexical_score"], 3);
            assert!(found[0].get("outcomes").is_none());
        }
        outcome(&writer, "project_a", &stored.problem_id, "helped").await;
        for store in [&writer, &reader] {
            assert_eq!(lessons(store, q.clone()).await[0]["outcomes"]["helped"], 1);
        }
        retire_case(
            &writer,
            context("project_a", START_MS),
            &stored.problem_id,
            "quota removed".into(),
            None,
        )
        .await
        .unwrap();
        for store in [&writer, &reader] {
            assert_eq!(
                abstention(store, q.clone()).await,
                RecallAbstention::NoMatch
            );
            let mut audit = q.clone();
            audit.include_retired = true;
            assert_eq!(
                lessons(store, audit).await[0]["retired"]["reason"],
                "quota removed"
            );
        }
    }

    #[tokio::test]
    async fn recall_refreshes_after_the_worker_detects_an_external_link_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let case = quota_case(&store, "project_a", START_MS, json!({})).await;
        let q = query("project_a", "quota");
        assert_eq!(lessons(&store, q.clone()).await.len(), 1);
        store.rebaseline_external_mutation_probe();

        let peer = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
        let changed = peer
            .execute(
                "UPDATE artifact_links SET link_kind = 'retrieval_projection_part'
                 WHERE artifact_id = ?1 AND link_kind = 'retrieval_projection'",
                [case.lesson_id],
            )
            .unwrap();
        assert_eq!(changed, 1);
        assert!(matches!(
            store.probe_external_mutation().await,
            ExternalMutationOutcome::External { .. }
        ));
        assert_eq!(abstention(&store, q).await, RecallAbstention::NoMatch);
    }

    #[tokio::test]
    async fn recall_drops_a_lesson_when_its_last_projection_link_is_purged() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        quota_case(&store, "project_a", START_MS, json!({})).await;
        let ids = store
            .search_task_projection_chunk_ids(
                &tenant(),
                &TaskSearchFilters {
                    artifact_role: Some("experience_lesson".into()),
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(ids.len(), 1);
        let q = query("project_a", "quota");
        assert_eq!(lessons(&store, q.clone()).await.len(), 1);
        assert!(store.delete(&tenant(), &ids[0]).await.unwrap());
        assert_eq!(
            store
                .metadata()
                .hard_delete_chunks(&tenant(), &ids)
                .unwrap(),
            1
        );
        assert_eq!(abstention(&store, q).await, RecallAbstention::NoMatch);
    }

    #[tokio::test]
    async fn evolve_scopes_synced_and_untargeted_outcomes_by_head_creation_time() {
        let store = MemoryStore::new();
        let line = envelope(
            "EXP-11",
            "Use the default partition",
            json!({"outcomes":{"helped":5}}),
        );
        assert_eq!(ingest(&store, "project_a", &[line]).await["created"], 1);
        let original = lessons(&store, query("project_a", "sbatch")).await;
        let id = original[0]["artifact"]["experience"]["problem_id"]
            .as_str()
            .unwrap();
        outcome(&store, "project_a", id, "failed").await;
        let update = case_json(
            "quota",
            &["sbatch"],
            "Set the account.",
            json!({"machine":"dori"}),
        );
        memd::experience::evolve_case(
            &store,
            context("project_a", START_MS),
            id,
            serde_json::from_value::<CaseFile>(update).unwrap(),
            None,
            true,
        )
        .await
        .unwrap();
        let bundle = export_bundle(&store, &tenant(), &[id.to_owned()])
            .await
            .unwrap();

        // Model a legacy outcome with no lesson ID. Keep observation times
        // unchanged so only the store creation times determine the cutoff.
        for offset in [-1, 0, 1] {
            let mut fixture = bundle.clone();
            for event in &mut fixture.artifacts {
                match &mut event.experience {
                    Some(ExperienceEvent::Correction { .. }) => event.timestamp_created = START_MS,
                    Some(ExperienceEvent::OutcomeSync { .. }) => {
                        event.timestamp_created = START_MS + offset
                    }
                    Some(ExperienceEvent::Outcome { lesson_id, .. }) => {
                        *lesson_id = None;
                        event.related_artifact_ids = vec![id.to_owned()];
                        event.timestamp_created = START_MS + offset;
                    }
                    _ => {}
                }
            }
            let replica = MemoryStore::new();
            import_bundle(&replica, &tenant(), fixture).await.unwrap();
            let history = resolve_case(&replica, &tenant(), id).await.unwrap();
            assert_eq!(
                history.outcomes,
                OutcomeCounts {
                    helped: 5,
                    failed: 1,
                    not_applicable: 0
                }
            );
            let expected = if offset < 0 {
                OutcomeCounts::default()
            } else {
                history.outcomes
            };
            let host = recent_host_lessons(&replica, &tenant(), "dori", &[], 5)
                .await
                .unwrap();
            assert_eq!(host[0].outcomes, expected);
            let review = reflect(
                &replica,
                ReflectQuery {
                    tenant_id: tenant(),
                    project_id: ProjectId::from("project_a"),
                    project_only: false,
                    min_helped: 5,
                    limit: 5,
                },
            )
            .await
            .unwrap();
            assert_eq!(review.promote_candidates.len(), usize::from(offset >= 0));
            assert_eq!(review.failing_cases.len(), usize::from(offset >= 0));
            let hits = lessons(&replica, query("project_a", "sbatch")).await;
            assert_eq!(
                hits[0].get("outcomes"),
                (offset >= 0).then_some(&json!(expected))
            );
        }
    }

    #[tokio::test]
    async fn visibility_private_lessons_do_not_fill_the_host_window() {
        let store = MemoryStore::new();
        let machine = json!({"machine":"host"});
        let shared = note(
            &store,
            "project_a",
            START_MS,
            case_json("shared", &["cache"], "shared fix", machine.clone()),
            None,
        )
        .await;
        for i in 0..memd::experience::HOST_LESSON_WINDOW {
            let mut case = case_json(
                &format!("private {i}"),
                &["cache"],
                "private fix",
                machine.clone(),
            );
            case["visibility"] = json!("project");
            note(&store, "project_b", START_MS + 1, case, None).await;
        }
        let host = recent_host_lessons(&store, &tenant(), "host", &[], 5)
            .await
            .unwrap();
        assert_eq!(host.len(), 1);
        assert_eq!(host[0].lesson_id, shared.lesson_id);
    }

    #[tokio::test]
    async fn visibility_recall_skips_an_unresolvable_private_case_in_another_project() {
        let store = MemoryStore::new();
        let mut case = case_json("private", &["cache"], "private fix", json!({}));
        case["visibility"] = json!("project");
        let private = note(&store, "project_b", START_MS, case, None).await;
        let mut duplicate = store
            .get_task_artifact(&tenant(), &private.problem_id)
            .await
            .unwrap()
            .unwrap();
        duplicate.artifact_id = "second-problem".to_string();
        store.add_task_artifact(duplicate, vec![]).await.unwrap();
        let mut q = query("project_a", "cache");
        q.include_shared = true;
        assert!(matches!(
            retrieve_lessons(&store, q).await.unwrap(),
            LessonRecall::Abstain {
                reason: RecallAbstention::NoMatch
            }
        ));
    }

    #[tokio::test]
    async fn outcomes_add_up_and_never_become_searchable_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let stored = quota_case(&store, "project_a", START_MS, json!({})).await;
        let rows = chunk_rows(dir.path());

        let case = resolve_case(&store, &tenant(), &stored.problem_id)
            .await
            .unwrap();
        let json = serde_json::to_value(&case).unwrap();
        assert!(json.get("outcomes").is_none() && json.get("retired").is_none());
        let restored: ExperienceCase = serde_json::from_value(json).unwrap();
        assert_eq!(restored, case);

        outcome(&store, "project_a", &stored.problem_id, "helped").await;
        outcome(&store, "project_a", &stored.problem_id, "helped").await;
        outcome(&store, "project_a", &stored.problem_id, "not_applicable").await;
        let last = outcome(&store, "project_b", &stored.problem_id, "failed").await;
        assert_eq!(last["lesson_id"], stored.lesson_id);
        assert_eq!(
            last["outcomes"],
            json!({"helped": 2, "failed": 1, "not_applicable": 1})
        );

        let case = resolve_case(&store, &tenant(), &stored.problem_id)
            .await
            .unwrap();
        assert_eq!(
            case.outcomes,
            OutcomeCounts {
                helped: 2,
                failed: 1,
                not_applicable: 1
            }
        );
        assert_eq!(case.events.len(), 4 + 4);
        assert_eq!(chunk_rows(dir.path()), rows, "an outcome wrote a chunk row");

        let found = lessons(&store, query("project_b", "sbatch quota")).await;
        assert_eq!(
            found[0]["outcomes"],
            json!({"helped": 2, "failed": 1, "not_applicable": 1})
        );
    }

    #[tokio::test]
    async fn a_project_only_case_takes_no_outcome_or_retirement_from_another_project() {
        let store = MemoryStore::new();
        let mut case = case_json("private", &["private"], "Keep it.", json!({}));
        case["visibility"] = json!("project");
        let stored = note(&store, "project_a", START_MS, case, None).await;

        let error = record_outcome(
            &store,
            context("project_b", START_MS),
            &stored.problem_id,
            ExperienceOutcomeKind::Helped,
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("another project"), "{error}");
        let error = retire_case(
            &store,
            context("project_b", START_MS),
            &stored.problem_id,
            "not mine".to_string(),
            None,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("another project"), "{error}");
    }

    #[tokio::test]
    async fn a_retired_case_leaves_recall_until_asked_for() {
        let store = MemoryStore::new();
        let stored = quota_case(&store, "project_a", START_MS, json!({})).await;

        let retired = retire_case(
            &store,
            context("project_a", START_MS),
            &stored.problem_id,
            "the partition was removed".to_string(),
            Some("EXP-99".to_string()),
        )
        .await
        .unwrap();
        assert!(retired.changed);
        assert_eq!(retired.retired.reason, "the partition was removed");
        assert_eq!(retired.retired.superseded_by.as_deref(), Some("EXP-99"));

        assert_eq!(
            abstention(&store, query("project_a", "sbatch quota")).await,
            RecallAbstention::NoMatch
        );
        let mut with_retired = query("project_a", "sbatch quota");
        with_retired.include_retired = true;
        let found = lessons(&store, with_retired).await;
        assert_eq!(found[0]["retired"]["reason"], "the partition was removed");
        assert_eq!(found[0]["retired"]["superseded_by"], "EXP-99");

        let before = resolve_case(&store, &tenant(), &stored.problem_id)
            .await
            .unwrap()
            .events
            .len();
        let again = retire_case(
            &store,
            context("project_a", START_MS),
            &stored.problem_id,
            "the partition was removed".to_string(),
            Some("EXP-99".to_string()),
        )
        .await
        .unwrap();
        assert!(!again.changed);
        assert_eq!(
            resolve_case(&store, &tenant(), &stored.problem_id)
                .await
                .unwrap()
                .events
                .len(),
            before
        );
    }

    #[tokio::test]
    async fn a_bundle_carries_outcomes_and_retirement_without_rows_for_them() {
        let source = MemoryStore::new();
        let stored = quota_case(&source, "project_a", START_MS, json!({})).await;
        outcome(&source, "project_a", &stored.problem_id, "helped").await;
        retire_case(
            &source,
            context("project_a", START_MS),
            &stored.problem_id,
            "obsolete".to_string(),
            None,
        )
        .await
        .unwrap();
        let bundle = export_bundle(&source, &tenant(), std::slice::from_ref(&stored.problem_id))
            .await
            .unwrap();
        assert_eq!(bundle.artifacts.len(), 4 + 2);

        let dir = tempfile::tempdir().unwrap();
        let target = open_store(dir.path());
        let report = import_bundle(&target, &tenant(), bundle.clone())
            .await
            .unwrap();
        assert_eq!(report.inserted_artifact_ids.len(), 6);
        assert_eq!(chunk_rows(dir.path()), 4);
        let case = resolve_case(&target, &tenant(), &stored.problem_id)
            .await
            .unwrap();
        assert_eq!(case.outcomes.helped, 1);
        assert_eq!(case.retired.unwrap().reason, "obsolete");

        let replay = import_bundle(&target, &tenant(), bundle).await.unwrap();
        assert!(replay.inserted_artifact_ids.is_empty());
        assert_eq!(replay.replayed_artifact_ids.len(), 6);
    }

    #[tokio::test]
    async fn a_jsonl_batch_stores_new_cases_and_only_syncs_the_ones_it_knows() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let raw = case_json("plain case", &["plain"], "Do the plain thing.", json!({})).to_string();
        let lines = vec![
            raw,
            String::new(),
            envelope(
                "EXP-1",
                "First fix.",
                json!({"project": "hub_project", "outcomes": {"helped": 7, "failed": 1, "not_applicable": 0}}),
            ),
            envelope(
                "EXP-2",
                "Second fix.",
                json!({"retired": {"reason": "wrong", "superseded_by": "EXP-1", "at": "2026-11-30T00:00:00Z", "by": "owner"}}),
            ),
            "{not json".to_string(),
            json!({"case": {"problem": "p"}, "shared_id": "EXP-3"}).to_string(),
            envelope("EXP-4", "Fourth fix.", json!({"retired": true})),
            envelope("EXP-5", "Fifth fix.", json!({"surprise": 1})),
            envelope("EXP-6", "Sixth fix.", json!({"retired": {"reason": "  "}})),
        ];

        let report = ingest(&store, "project_a", &lines).await;
        assert_eq!(report["processed"], 8, "{report}");
        assert_eq!(report["created"], 3);
        assert_eq!(report["updated"], 0);
        assert_eq!(report["replayed"], 0);
        assert_eq!(report["failed"], 5);
        let failed_lines: Vec<u64> = report["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|error| error["line"].as_u64().unwrap())
            .collect();
        assert_eq!(failed_lines, [5, 6, 7, 8, 9]);
        assert_eq!(chunk_rows(dir.path()), 3);
        assert_eq!(task_count(&store).await, 3);

        let mut all = query("hub_project", "sbatch");
        all.include_retired = true;
        let found = lessons(&store, all.clone()).await;
        let by_shared_id = |found: &[Value], id: &str| {
            found
                .iter()
                .find(|lesson| lesson["shared_id"] == id)
                .unwrap_or_else(|| panic!("{id} not found"))
                .clone()
        };
        let first = by_shared_id(&found, "EXP-1");
        assert_eq!(first["artifact"]["project_id"], "hub_project");
        assert_eq!(
            first["outcomes"],
            json!({"helped": 7, "failed": 1, "not_applicable": 0})
        );
        assert_eq!(by_shared_id(&found, "EXP-2")["retired"]["reason"], "wrong");

        assert_eq!(task_count(&store).await, 3);
        let report = ingest(&store, "project_a", &lines).await;
        assert_eq!(report["created"], 0, "{report}");
        assert_eq!(report["replayed"], 3);
        assert_eq!(report["updated"], 0);
        assert_eq!(task_count(&store).await, 3);

        let report = ingest(
            &store,
            "project_z",
            &[
                envelope(
                    "EXP-1",
                    "Edited fix.",
                    json!({"outcomes": {"helped": 9, "failed": 1}}),
                ),
                envelope("EXP-2", "Second fix.", json!({"retired": false})),
                envelope("EXP-2", "Second fix.", json!({"retired": null})),
            ],
        )
        .await;
        assert_eq!(report["updated"], 2, "{report}");
        assert_eq!(report["replayed"], 1);
        assert_eq!(report["created"], 0);
        assert_eq!(task_count(&store).await, 3);
        let found = lessons(&store, all).await;
        assert_eq!(by_shared_id(&found, "EXP-1")["outcomes"]["helped"], 9);
        assert!(by_shared_id(&found, "EXP-2").get("retired").is_none());

        let first_problem = first["artifact"]["experience"]["problem_id"]
            .as_str()
            .unwrap();
        let recorded = outcome(&store, "hub_project", first_problem, "helped").await;
        assert_eq!(recorded["outcomes"]["helped"], 10);
        let report = ingest(
            &store,
            "project_a",
            &[envelope(
                "EXP-1",
                "First fix.",
                json!({"outcomes": {"helped": 9, "failed": 1}}),
            )],
        )
        .await;
        assert_eq!(report["replayed"], 1, "{report}");
        let case = resolve_case(&store, &tenant(), first_problem)
            .await
            .unwrap();
        assert_eq!(case.outcomes.helped, 10);
        let syncs = case
            .events
            .iter()
            .filter(|event| matches!(event.experience, Some(ExperienceEvent::OutcomeSync { .. })))
            .count();
        assert_eq!(syncs, 2);
    }

    #[tokio::test]
    async fn reflect_names_promote_candidates_and_failing_cases_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let slurm = json!({"tool": "slurm", "machine": "dori"});
        let helped = quota_case(&store, "project_a", START_MS, slurm.clone()).await;
        for _ in 0..3 {
            outcome(&store, "project_a", &helped.problem_id, "helped").await;
        }
        let repeat = note(
            &store,
            "project_a",
            START_MS + 100,
            case_json(
                "sbatch quota again",
                &["sbatch", "quota", "again"],
                "Check the account first.",
                slurm.clone(),
            ),
            None,
        )
        .await;
        let failing = note(
            &store,
            "project_a",
            START_MS + 200,
            case_json("srun hangs", &["srun", "hangs"], "Pass --pty.", slurm),
            None,
        )
        .await;
        outcome(&store, "project_a", &failing.problem_id, "failed").await;
        let retired = note(
            &store,
            "project_a",
            START_MS + 300,
            case_json("old", &["old"], "Old advice.", json!({})),
            None,
        )
        .await;
        retire_case(
            &store,
            context("project_a", START_MS),
            &retired.problem_id,
            "obsolete".to_string(),
            None,
        )
        .await
        .unwrap();
        note(
            &store,
            "project_b",
            START_MS + 400,
            case_json(
                "shared elsewhere",
                &["elsewhere"],
                "Shared advice.",
                json!({}),
            ),
            None,
        )
        .await;
        let mut private = case_json(
            "private elsewhere",
            &["private"],
            "Private advice.",
            json!({}),
        );
        private["visibility"] = json!("project");
        note(&store, "project_b", START_MS + 500, private, None).await;

        let reflect_query = |project_only: bool, min_helped: u64| ReflectQuery {
            tenant_id: tenant(),
            project_id: ProjectId::from("project_a"),
            project_only,
            min_helped,
            limit: 20,
        };
        let artifacts_before = store.list_tasks(&tenant(), None, 1000).await.unwrap();
        let reflection = reflect(&store, reflect_query(false, 3)).await.unwrap();
        assert_eq!(
            store.list_tasks(&tenant(), None, 1000).await.unwrap(),
            artifacts_before
        );

        assert_eq!(reflection.active_count, 4);
        assert_eq!(reflection.retired_count, 1);
        assert_eq!(reflection.unverified_observed_count, 4);
        assert_eq!(reflection.executed_count, 0);
        assert_eq!(reflection.zero_reuse_count, 2);
        let ids = |cases: &[memd::experience::ReflectCase]| {
            cases
                .iter()
                .map(|case| case.problem_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&reflection.promote_candidates),
            [helped.problem_id.clone(), repeat.problem_id.clone()]
        );
        assert_eq!(reflection.promote_candidates[0].cluster_size, 2);
        assert_eq!(
            reflection.promote_candidates[0].similar_problem_ids,
            std::slice::from_ref(&repeat.problem_id)
        );
        assert_eq!(
            ids(&reflection.failing_cases),
            std::slice::from_ref(&failing.problem_id)
        );

        let stricter = reflect(&store, reflect_query(false, 4)).await.unwrap();
        assert_eq!(stricter.promote_candidates.len(), 2);
        assert!(stricter
            .promote_candidates
            .iter()
            .all(|case| case.cluster_size == 2));

        let own = reflect(&store, reflect_query(true, 3)).await.unwrap();
        assert_eq!(own.active_count, 3);
    }

    #[tokio::test]
    async fn host_lessons_are_the_shared_active_lessons_of_the_machine_best_first() {
        let store = MemoryStore::new();
        let host_case = |name: &str, machine: &str| {
            case_json(
                &format!("{name} problem"),
                &[name],
                &format!("{name} fix."),
                json!({"machine": machine}),
            )
        };
        let plain = note(
            &store,
            "project_a",
            START_MS,
            host_case("plain", "Dori:ln009"),
            None,
        )
        .await;
        let helped = note(
            &store,
            "project_b",
            START_MS + 100,
            host_case("helped", "dori"),
            Some("EXP-7"),
        )
        .await;
        outcome(&store, "project_b", &helped.problem_id, "helped").await;
        outcome(&store, "project_b", &helped.problem_id, "helped").await;
        let failed = note(
            &store,
            "project_a",
            START_MS + 200,
            host_case("failed", "dori"),
            None,
        )
        .await;
        outcome(&store, "project_a", &failed.problem_id, "helped").await;
        outcome(&store, "project_a", &failed.problem_id, "failed").await;
        let shown = note(
            &store,
            "project_a",
            START_MS + 300,
            host_case("shown", "dori"),
            None,
        )
        .await;
        let retired = note(
            &store,
            "project_a",
            START_MS + 400,
            host_case("retired", "dori"),
            None,
        )
        .await;
        retire_case(
            &store,
            context("project_a", START_MS),
            &retired.problem_id,
            "obsolete".to_string(),
            None,
        )
        .await
        .unwrap();
        note(
            &store,
            "project_a",
            START_MS + 500,
            host_case("elsewhere", "nelli-gpu"),
            None,
        )
        .await;
        let mut private = host_case("private", "dori");
        private["visibility"] = json!("project");
        note(&store, "project_a", START_MS + 600, private, None).await;

        let found = recent_host_lessons(
            &store,
            &tenant(),
            "dori",
            std::slice::from_ref(&shown.problem_id),
            10,
        )
        .await
        .unwrap();
        let ids: Vec<String> = found
            .iter()
            .map(|lesson| lesson.problem_id.clone())
            .collect();
        assert_eq!(
            ids,
            [
                helped.problem_id.clone(),
                failed.problem_id.clone(),
                plain.problem_id.clone()
            ]
        );
        assert_eq!(found[0].shared_id.as_deref(), Some("EXP-7"));
        assert_eq!(found[0].outcomes.helped, 2);

        let on_node = recent_host_lessons(&store, &tenant(), "LN009", &[], 10)
            .await
            .unwrap();
        assert_eq!(on_node.len(), 1);
        assert_eq!(on_node[0].problem_id, plain.problem_id);
        let limited = recent_host_lessons(&store, &tenant(), "dori", &[], 1)
            .await
            .unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].problem_id, helped.problem_id);

        // Wall-clock freshness: a 100-day-old host lesson leaves startup Host Gotchas.
        let now = found[0].created_at_ms + 100 * 86_400_000;
        let expired = recent_host_lessons_at(&store, &tenant(), "dori", &[], 10, Some(now))
            .await
            .unwrap();
        assert!(
            expired.is_empty(),
            "host lessons older than 90d should expire from startup digest"
        );
    }

    #[tokio::test]
    async fn host_lessons_filter_expired_imports_before_window_and_enforce_decay_boundaries() {
        const DAY_MS: i64 = 86_400_000;
        let store = MemoryStore::new();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            + 60_000;
        let host_case = |name: &str, machine: &str| {
            case_json(
                &format!("{name} problem"),
                &[name],
                &format!("{name} fix."),
                json!({"machine": machine}),
            )
        };

        // 1) A fresh 1-day-old lesson must NOT be crowded out of the 50-item window
        // by 51 later-imported lessons whose observed event_time is 120 days old.
        let fresh_ts = now_ms - DAY_MS;
        let fresh = note(
            &store,
            "proj_fresh",
            fresh_ts,
            host_case("fresh", "dori"),
            Some("EXP-FRESH"),
        )
        .await;
        for i in 0..51 {
            // Imported recently (timestamp_created = now), but observed 120d ago.
            let old_obs = now_ms - 120 * DAY_MS - i;
            note(
                &store,
                "proj_import",
                old_obs,
                host_case(&format!("stale_{i}"), "dori"),
                None,
            )
            .await;
        }
        let timed = recent_host_lessons_at(&store, &tenant(), "dori", &[], 10, Some(now_ms))
            .await
            .unwrap();
        assert_eq!(
            timed.len(),
            1,
            "expired imports must not evict fresh lesson"
        );
        assert_eq!(timed[0].problem_id, fresh.problem_id);

        // 2) Exact 30d / 60d / 90d decay and cutoff boundaries on a clean store.
        let bstore = MemoryStore::new();
        let add_with_helped = |age_days: i64, helped_n: usize, tag: &'static str| {
            let bstore = &bstore;
            async move {
                let ts = now_ms - age_days * DAY_MS;
                let saved = note(bstore, "proj_b", ts, host_case(tag, "dori"), None).await;
                for _ in 0..helped_n {
                    outcome(bstore, "proj_b", &saved.problem_id, "helped").await;
                }
                saved
            }
        };
        // <=30d keeps full helped (2), 31..=60d halves helped (4 -> 2; 6 -> 3),
        // 61..=90d zeroes helped (10 -> 0), >90d expires completely.
        let at_30d = add_with_helped(30, 3, "30d").await; // effective = 3
        let at_31d = add_with_helped(31, 4, "31d").await; // effective = 4 / 2 = 2
        let at_60d = add_with_helped(60, 4, "60d").await; // effective = 4 / 2 = 2 (older than 31d)
        let at_61d = add_with_helped(61, 10, "61d").await; // effective = 0
        let at_90d = add_with_helped(90, 10, "90d").await; // effective = 0 (kept at exact 90d)
        let at_91d = add_with_helped(91, 20, "91d").await; // expired (>90d)

        let ranked = recent_host_lessons_at(&bstore, &tenant(), "dori", &[], 10, Some(now_ms))
            .await
            .unwrap();
        let ids: Vec<&str> = ranked.iter().map(|h| h.problem_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                at_30d.problem_id.as_str(),
                at_31d.problem_id.as_str(),
                at_60d.problem_id.as_str(),
                at_61d.problem_id.as_str(),
                at_90d.problem_id.as_str(),
            ]
        );
        assert!(!ids.contains(&at_91d.problem_id.as_str()));

        // Untimed call preserves non-expiring raw-helped ranking (91d with 20 helped wins).
        let untimed = recent_host_lessons(&bstore, &tenant(), "dori", &[], 10)
            .await
            .unwrap();
        assert_eq!(untimed.len(), 6);
        assert_eq!(untimed[0].problem_id, at_91d.problem_id);
    }

    #[tokio::test]
    async fn reflect_excludes_cases_with_conflicted_lesson_heads() {
        let store = MemoryStore::new();
        let stored = quota_case(&store, "project_a", START_MS, json!({})).await;
        let mut conflicting = memd::experience::ConditionalLesson {
            problem_id: stored.problem_id.clone(),
            supporting_check_id: stored.check_id.clone(),
            guidance: "Use the contradictory guidance.".to_string(),
            symptom_terms: vec!["sbatch".to_string(), "quota".to_string()],
            applicability: memd::experience::LessonApplicability::default(),
            visibility: memd::experience::LessonVisibility::Shared,
            evidence: memd::experience::LessonEvidence::Observed,
            context: Default::default(),
            links: Vec::new(),
            conflicts_with: vec![stored.lesson_id.clone()],
        };
        conflicting.applicability.tool = Some("sbatch".to_string());
        memd::experience::record(
            &store,
            context("project_a", START_MS + 500),
            memd::experience::RecordEvent::Lesson(conflicting),
        )
        .await
        .unwrap();
        for _ in 0..5 {
            outcome(&store, "project_a", &stored.problem_id, "helped").await;
        }

        let reflection = reflect(
            &store,
            ReflectQuery {
                tenant_id: tenant(),
                project_id: ProjectId::from("project_a"),
                project_only: false,
                min_helped: 1,
                limit: 10,
            },
        )
        .await
        .unwrap();
        assert_eq!(reflection.active_count, 0);
        assert!(reflection.promote_candidates.is_empty());
    }
}
