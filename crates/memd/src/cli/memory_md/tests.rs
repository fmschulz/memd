use super::collect::*;
use super::evaluate::*;
use super::rank::*;
use super::render::*;
use super::state::*;
use super::*;
use crate::store::{
    DuplicateHealth, HealthCounts, IndexCoverageHealth, PayloadHealth, StoreHealthSnapshot,
    StoreStats,
};
use crate::types::{ChunkId, ChunkStatus, ChunkType, MemoryChunk, ProjectId};

#[test]
fn atomic_replace_overwrites_complete_file_and_cleans_temps() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("memory.md");
    fs::write(&output, "old complete file\n").unwrap();

    atomic_replace(&output, b"new complete file\n").unwrap();

    assert_eq!(fs::read_to_string(&output).unwrap(), "new complete file\n");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

    let blocked = dir.path().join("blocked.md");
    fs::create_dir(&blocked).unwrap();
    assert!(atomic_replace(&blocked, b"must not publish").is_err());
    assert!(blocked.is_dir());
    assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

#[cfg(unix)]
#[test]
fn atomic_replace_preserves_existing_output_symlink() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("generated-memory.md");
    let output = dir.path().join("memory.md");
    fs::write(&target, "old complete file\n").unwrap();
    symlink("generated-memory.md", &output).unwrap();

    atomic_replace(&output, b"new complete file\n").unwrap();

    assert!(fs::symlink_metadata(&output)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&target).unwrap(), "new complete file\n");
}

#[cfg(unix)]
#[test]
fn atomic_replace_preserves_dangling_output_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();

    let relative_target = dir.path().join("relative-target.md");
    let relative_output = dir.path().join("relative-output.md");
    symlink("relative-target.md", &relative_output).unwrap();
    atomic_replace(&relative_output, b"relative\n").unwrap();
    assert!(fs::symlink_metadata(&relative_output)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&relative_target).unwrap(), "relative\n");
    assert_eq!(fs::read_to_string(&relative_output).unwrap(), "relative\n");

    let absolute_target = dir.path().join("absolute-target.md");
    let absolute_output = dir.path().join("absolute-output.md");
    symlink(&absolute_target, &absolute_output).unwrap();
    atomic_replace(&absolute_output, b"absolute\n").unwrap();
    assert!(fs::symlink_metadata(&absolute_output)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&absolute_target).unwrap(), "absolute\n");
    assert_eq!(fs::read_to_string(&absolute_output).unwrap(), "absolute\n");

    let links = dir.path().join("links");
    let targets = dir.path().join("targets");
    fs::create_dir(&links).unwrap();
    fs::create_dir(&targets).unwrap();
    let chained_output = dir.path().join("chained-output.md");
    let intermediate = links.join("intermediate.md");
    let chained_target = targets.join("chained-target.md");
    symlink("links/intermediate.md", &chained_output).unwrap();
    symlink("../targets/chained-target.md", &intermediate).unwrap();
    atomic_replace(&chained_output, b"chained\n").unwrap();
    assert!(fs::symlink_metadata(&chained_output)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(fs::symlink_metadata(&intermediate)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&chained_target).unwrap(), "chained\n");
    assert_eq!(fs::read_to_string(&chained_output).unwrap(), "chained\n");
}

#[cfg(unix)]
#[test]
fn atomic_replace_symlink_errors_leave_no_temp_files() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let cycle_a = dir.path().join("cycle-a.md");
    let cycle_b = dir.path().join("cycle-b.md");
    symlink("cycle-b.md", &cycle_a).unwrap();
    symlink("cycle-a.md", &cycle_b).unwrap();
    assert!(atomic_replace(&cycle_a, b"must not publish").is_err());
    assert!(fs::symlink_metadata(&cycle_a)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(fs::symlink_metadata(&cycle_b)
        .unwrap()
        .file_type()
        .is_symlink());

    let missing_parent_output = dir.path().join("missing-parent-output.md");
    symlink("missing/target.md", &missing_parent_output).unwrap();
    assert!(atomic_replace(&missing_parent_output, b"must not publish").is_err());
    assert!(fs::symlink_metadata(&missing_parent_output)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!dir.path().join("missing").exists());
    assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

#[cfg(unix)]
#[test]
fn atomic_replace_honors_existing_file_write_access() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("readonly.md");
    fs::write(&output, "old\n").unwrap();
    fs::set_permissions(&output, fs::Permissions::from_mode(0o444)).unwrap();

    let account_can_write = OpenOptions::new().write(true).open(&output).is_ok();
    let result = atomic_replace(&output, b"replacement\n");
    if account_can_write {
        result.expect("replacement should match the account's successful write probe");
        assert_eq!(fs::read_to_string(&output).unwrap(), "replacement\n");
    } else {
        assert!(
            result.is_err(),
            "replacement must fail when the account cannot open the existing file for writing"
        );
        assert_eq!(fs::read_to_string(&output).unwrap(), "old\n");
        assert_eq!(
            fs::metadata(&output).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }
    assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

#[cfg(unix)]
#[test]
fn atomic_replace_preserves_permissions_and_creates_private_files() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("existing.md");
    fs::write(&existing, "old\n").unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o640)).unwrap();

    atomic_replace(&existing, b"replacement\n").unwrap();
    assert_eq!(
        fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
        0o640
    );

    let new_output = dir.path().join("new.md");
    atomic_replace(&new_output, b"new\n").unwrap();
    assert_eq!(
        fs::metadata(new_output).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn explicit_priority_scales_small_values_and_caps_large_values() {
    assert_eq!(explicit_priority(&["priority:7".to_string()]), Some(70.0));
    assert_eq!(
        explicit_priority(&["importance:120".to_string()]),
        Some(100.0)
    );
}

#[test]
fn union_dedup_assigns_cross_section_duplicates_to_project() {
    let mut project = vec![make_takeaway(
        "shared",
        "Decision: keep tenant-scoped cache keys.",
        vec!["kind:decision", "topic:cache-scope"],
        "decision",
    )];
    let mut global = vec![
        make_takeaway(
            "shared",
            "Decision: keep tenant-scoped cache keys.",
            vec!["kind:decision", "topic:cache-scope"],
            "decision",
        ),
        make_takeaway(
            "paraphrase",
            "Cache scope decision for every project.",
            vec!["topic:cache-scope"],
            "summary",
        ),
    ];
    let suppressed = dedupe_memory_md_union(&mut project, &mut global);
    assert_eq!(project.len(), 1);
    assert!(global.is_empty());
    assert_eq!(suppressed.len(), 2);
}

#[test]
fn union_dedup_collapses_lineage_equivalent_items() {
    let mut project = vec![make_takeaway(
        "source-a",
        "Original cache incident resolution.",
        vec!["kind:decision"],
        "decision",
    )];
    let mut global = vec![make_takeaway(
        "consolidated-a",
        "Reusable tenant isolation rule.",
        vec!["kind:evidence", "supersedes:source-a,source-b"],
        "summary",
    )];

    let suppressed = dedupe_memory_md_union(&mut project, &mut global);

    assert_eq!(project.len(), 1);
    assert!(global.is_empty());
    assert_eq!(
        suppressed
            .get(&("machine_wide".to_string(), "consolidated-a".to_string()))
            .map(String::as_str),
        Some("duplicate_lineage:source-a")
    );
}

#[test]
fn generic_repo_tags_do_not_collapse_unrelated_takeaways() {
    let mut project = vec![make_takeaway(
        "cache",
        "Cache eviction uses bounded least recently used entries.",
        vec!["repo:memd", "kind:decision"],
        "decision",
    )];
    let mut global = vec![make_takeaway(
        "backup",
        "SQLite backup validation checks restored ledger rows.",
        vec!["repo:memd", "kind:evidence"],
        "summary",
    )];

    let suppressed = dedupe_memory_md_union(&mut project, &mut global);

    assert!(suppressed.is_empty());
    assert_eq!(project.len(), 1);
    assert_eq!(global.len(), 1);
}

#[test]
fn scope_path_normalization_warns_only_on_real_drift() {
    let dir = tempfile::tempdir().unwrap();
    let configured_same = format!("{}/.", dir.path().display());
    assert!(scope_path_drift_warning(&configured_same, dir.path()).is_none());

    let drift = dir.path().join("other");
    let warning =
        scope_path_drift_warning(drift.to_str().unwrap(), dir.path()).expect("drift warning");
    assert!(warning.contains("scope mismatch"));
}

#[test]
fn scan_candidate_filter_reasons_gate_admission() {
    let no_tags: Vec<String> = Vec::new();
    for status in [
        ChunkStatus::Candidate,
        ChunkStatus::Deleted,
        ChunkStatus::Error,
        ChunkStatus::Superseded,
        ChunkStatus::Expired,
    ] {
        assert_eq!(
            scan_candidate_filter_reason(status, &no_tags, "Decision: keep it."),
            Some("not_visible")
        );
    }
    assert_eq!(
        scan_candidate_filter_reason(ChunkStatus::Final, &no_tags, ""),
        Some("empty_text")
    );
    let digest_tags = vec![
        "task:status:generated".to_string(),
        "task:role:highlight_library".to_string(),
    ];
    assert_eq!(
        scan_candidate_filter_reason(ChunkStatus::Final, &digest_tags, "Task digest."),
        Some("generated_digest_wrapper")
    );
    let fragment_tags = vec!["chunk_index:1".to_string()];
    assert_eq!(
        scan_candidate_filter_reason(
            ChunkStatus::Final,
            &fragment_tags,
            "and then continued from a prior chunk"
        ),
        Some("fragment_like")
    );
    let superseded_tags = vec!["kind:superseded".to_string()];
    assert_eq!(
        scan_candidate_filter_reason(ChunkStatus::Final, &superseded_tags, "Old lesson."),
        Some("superseded_tag")
    );
    assert_eq!(
        scan_candidate_filter_reason(
            ChunkStatus::Final,
            &["kind:decision".to_string()],
            "Decision: keep project scopes explicit."
        ),
        None
    );
}

#[tokio::test]
async fn scan_partitions_candidates_by_active_project_in_one_pass() {
    let tenant = TenantId::new("t").unwrap();
    let mut superseded = MemoryChunk::new(
        tenant.clone(),
        "Decision: replaced fact.",
        ChunkType::Decision,
    )
    .with_project(ProjectId::from("project-a"));
    superseded.status = ChunkStatus::Superseded;
    let chunks = vec![
        MemoryChunk::new(
            tenant.clone(),
            "Decision: active project fact.",
            ChunkType::Decision,
        )
        .with_project(ProjectId::from("project-a"))
        .with_tags(vec!["kind:decision".to_string()]),
        MemoryChunk::new(
            tenant.clone(),
            "Decision: other project fact.",
            ChunkType::Decision,
        )
        .with_project(ProjectId::from("project-b")),
        MemoryChunk::new(
            tenant.clone(),
            "Decision: tenant-wide fact.",
            ChunkType::Decision,
        ),
        superseded,
    ];
    let store = FakeHealthStore::new(chunks.len(), chunks);

    let ScanOutcome {
        project,
        machine_wide: global,
        explanations,
        project_scan,
        machine_scan,
    } = scan_takeaway_candidates(&store, &tenant, Some("project-a"))
        .await
        .unwrap();
    assert_eq!(project_scan.visible_rows, 1);
    assert_eq!(project_scan.excluded_by_status, 1);
    assert_eq!(machine_scan.visible_rows, 2);
    assert_eq!(machine_scan.excluded_by_status, 0);

    assert_eq!(
        project
            .iter()
            .map(|takeaway| takeaway.text.as_str())
            .collect::<Vec<_>>(),
        vec!["Decision: active project fact."]
    );
    assert_eq!(project[0].sources, BTreeSet::from(["scan".to_string()]));
    assert_eq!(
        global
            .iter()
            .map(|takeaway| takeaway.text.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Decision: other project fact.",
            "Decision: tenant-wide fact."
        ]
    );
    assert_eq!(explanations.len(), 4);
    assert!(explanations
        .iter()
        .all(|explanation| explanation.source == "scan"
            && explanation.mode == "scan"
            && explanation.query.is_empty()));
    assert_eq!(
        explanations
            .iter()
            .map(|explanation| explanation.raw_rank)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert_eq!(
        explanations
            .iter()
            .map(|explanation| explanation.section.as_str())
            .collect::<Vec<_>>(),
        vec!["project", "machine_wide", "machine_wide", "project"]
    );
    let filtered = explanations
        .iter()
        .find(|explanation| explanation.filter_reason.is_some())
        .expect("superseded chunk explanation");
    assert_eq!(filtered.filter_reason.as_deref(), Some("not_visible"));
    assert_eq!(filtered.display_status, "filtered");
}

#[test]
fn conditional_sentences_are_not_filtered_as_fragments() {
    assert!(!is_fragment_like_candidate(
        &[],
        "When rerunning failed tasks, use --force to overwrite stale outputs."
    ));
    assert!(!is_fragment_like_candidate(
        &[],
        "While debugging CI, inspect the failing job log before changing code."
    ));
    assert!(!is_fragment_like_candidate(
        &[],
        "Because the release workflow publishes from main, push a release branch first."
    ));
    assert!(is_fragment_like_candidate(
        &[],
        "and then continued from a prior chunk"
    ));
}

#[test]
fn startup_filters_remove_boilerplate_before_union_dedup() {
    let mut takeaways = vec![
        make_takeaway(
            "keep",
            "Validation: MEMD_EMBED_DEVICE cpu override fixed GPU contention. Agent action: Use MEMD_EMBED_DEVICE=cpu when GPU contention blocks embedding.",
            vec!["topic:embed-device", "priority:9"],
            "summary",
        ),
        make_takeaway(
            "drop-duplicate",
            "Validation: MEMD_EMBED_DEVICE cuda override fixed GPU contention. Agent action: Use MEMD_EMBED_DEVICE when GPU contention blocks embedding.",
            vec!["topic:embed-device", "priority:8"],
            "summary",
        ),
        make_takeaway(
            "drop-boilerplate",
            "Routine note without a concrete action or category signal.",
            vec![],
            "summary",
        ),
    ];
    for (idx, takeaway) in takeaways.iter_mut().enumerate() {
        takeaway.priority = (90 - idx) as f32;
    }

    let mut suppressed = filter_startup_takeaways(&mut takeaways);
    let mut global = Vec::new();
    suppressed.extend(
        dedupe_memory_md_union(&mut takeaways, &mut global)
            .into_iter()
            .map(|((_, id), reason)| (id, reason)),
    );
    let ids = takeaways
        .iter()
        .map(|takeaway| takeaway.chunk_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["keep"]);
    assert_eq!(
        suppressed.get("drop-boilerplate").map(String::as_str),
        Some("boilerplate_action")
    );
    assert!(suppressed
        .get("drop-duplicate")
        .map(|reason| reason.starts_with("duplicate_topic:"))
        .unwrap_or(false));
}

#[test]
fn memory_state_comes_from_the_candidate_scan() {
    let project = SectionScan {
        visible_rows: 5,
        admitted_rows: 3,
        read_rows: 5,
        unreadable_rows: 2,
        ..SectionScan::default()
    };
    let machine_wide = SectionScan {
        visible_rows: 4,
        read_rows: 4,
        unreadable_rows: 1,
        ..SectionScan::default()
    };
    let state = memory_state_from_scan(&project, &machine_wide);
    assert_eq!(state.visible_project_facts, 3);
    assert_eq!(state.visible_tenant_facts, 9);
    assert_eq!(state.unreadable_active_chunks, 3);
    assert!(state.scan_warnings.is_empty());

    let project_state = ProjectState {
        memory: state,
        ..make_project_state()
    };
    assert!(project_state_warnings(&project_state)
        .iter()
        .any(|warning| warning.contains("memory degraded: 3 active chunks")));
    assert_eq!(
        facts_health_line(&project_state),
        "facts: 3 visible in project project-a, 9 visible in tenant tenant-a"
    );
}

#[test]
fn only_the_project_cap_warns_in_the_digest() {
    let project = SectionScan {
        cap: Some(PROJECT_SCAN_MAX_ROWS),
        visible_rows: PROJECT_SCAN_MAX_ROWS + 1,
        read_rows: PROJECT_SCAN_MAX_ROWS,
        truncated: true,
        ..SectionScan::default()
    };
    let machine_wide = SectionScan {
        cap: Some(MACHINE_SCAN_MAX_ROWS),
        visible_rows: MACHINE_SCAN_MAX_ROWS + 7,
        read_rows: MACHINE_SCAN_MAX_ROWS,
        truncated: true,
        ..SectionScan::default()
    };
    let state = memory_state_from_scan(&project, &machine_wide);
    assert_eq!(
        state.scan_warnings,
        vec![
            "project scan truncated: read the newest 50000 of 50001 visible facts (cap 50000); older facts were not considered"
        ]
    );
}

#[tokio::test]
async fn listed_scan_drops_experience_projection_tags() {
    let tenant = TenantId::new("t").unwrap();
    let chunks = vec![
        MemoryChunk::new(
            tenant.clone(),
            "Task decision status recorded for task experience-x.",
            ChunkType::Decision,
        )
        .with_project(ProjectId::from("project-a"))
        .with_tags(vec![
            "task:kind:decision".to_string(),
            "task:role:experience_lesson".to_string(),
        ]),
        MemoryChunk::new(
            tenant.clone(),
            "Decision: keep the curated fact.",
            ChunkType::Decision,
        )
        .with_project(ProjectId::from("project-a")),
        MemoryChunk::new(
            tenant.clone(),
            "Task digest status generated for task t1.",
            ChunkType::Summary,
        )
        .with_project(ProjectId::from("project-a"))
        .with_tags(vec![
            "task:status:generated".to_string(),
            "task:role:highlight_library".to_string(),
        ]),
    ];
    let store = FakeHealthStore::new(chunks.len(), chunks);

    let outcome = scan_takeaway_candidates(&store, &tenant, Some("project-a"))
        .await
        .unwrap();

    assert_eq!(outcome.project.len(), 1);
    assert_eq!(outcome.project_scan.excluded_experience_projections, 1);
    assert_eq!(outcome.project_scan.excluded_generated_digests, 1);
    assert_eq!(outcome.project_scan.visible_rows, 1);
    assert!(outcome
        .explanations
        .iter()
        .any(|explanation| explanation.filter_reason.as_deref() == Some("experience_projection")));
}

#[test]
fn dedupe_ranks_first_and_keeps_the_best_window() {
    let mut project = (0..DEDUPE_WINDOW + 5)
        .map(|index| {
            let mut takeaway = make_takeaway(
                &format!("project-{index:03}"),
                &format!("Decision: unrelated fact number {index:03} about topic{index:03}."),
                vec!["kind:decision"],
                "decision",
            );
            takeaway.priority = index as f32;
            takeaway
        })
        .collect::<Vec<_>>();
    let mut global = Vec::new();

    let suppressed = dedupe_ranked_window(&mut project, &mut global);

    assert_eq!(project.len(), DEDUPE_WINDOW);
    assert_eq!(
        project[0].chunk_id,
        format!("project-{:03}", DEDUPE_WINDOW + 4)
    );
    assert_eq!(suppressed.len(), 5);
    assert_eq!(
        suppressed
            .get(&("project".to_string(), "project-000".to_string()))
            .map(String::as_str),
        Some("below_dedupe_window")
    );
}

#[test]
fn render_memory_md_caps_long_takeaway_text() {
    let takeaway = Takeaway {
        chunk_id: "chunk-a".to_string(),
        tenant_id: "tenant-a".to_string(),
        project_id: Some("project-a".to_string()),
        text: "word ".repeat(120),
        score: 1.0,
        priority: 42.0,
        chunk_type: "summary".to_string(),
        timestamp_created: 0,
        tags: vec!["kind:finish".to_string()],
        sources: BTreeSet::from(["scan".to_string()]),
    };
    let state = make_project_state();
    let rendered = render_memory_md(&state, &[takeaway], &[], &[], &[]);
    assert!(rendered.contains("## Project Fact Library"));
    assert!(rendered.contains("chunk-a"));
    assert!(rendered.contains("..."));
}

#[test]
fn render_memory_md_omits_empty_global_section() {
    let takeaway = Takeaway {
        chunk_id: "chunk-a".to_string(),
        tenant_id: "tenant-a".to_string(),
        project_id: Some("project-a".to_string()),
        text: "validated project lesson".to_string(),
        score: 1.0,
        priority: 42.0,
        chunk_type: "summary".to_string(),
        timestamp_created: 0,
        tags: vec!["kind:finish".to_string()],
        sources: BTreeSet::from(["scan".to_string()]),
    };
    let state = make_project_state();
    let rendered = render_memory_md(&state, &[takeaway], &[], &[], &[]);
    assert!(rendered.contains("## Project Fact Library"));
    assert!(!rendered.contains("## Machine-Wide Fact Library"));
}

#[test]
fn render_memory_md_groups_takeaways_by_signal_category() {
    let mut decision = make_takeaway(
        "decision",
        "Decision: keep project aliases explicit. Rationale: silent merging hides drift.",
        vec!["kind:decision"],
        "summary",
    );
    decision.priority = 80.0;
    decision.timestamp_created = 42;

    let mut fix = make_takeaway(
        "fix",
        "Validation: cargo test -p memd passed after the scoped startup change.",
        vec!["kind:finish"],
        "summary",
    );
    fix.priority = 70.0;

    let mut command = make_takeaway(
        "command",
        "Command: memd memory-md --project-dir . --output memory.md",
        vec!["kind:run"],
        "trace",
    );
    command.priority = 60.0;

    let state = make_project_state();
    let rendered = render_memory_md(&state, &[command, fix, decision], &[], &[], &[]);

    assert!(rendered.contains("### Decisions"));
    assert!(rendered.contains("### Validated Fixes"));
    assert!(rendered.contains("### Commands/Paths"));
    assert!(rendered.contains("- chunk: `decision`; priority: `80.0`; tags: `kind:decision`"));
    assert!(rendered.contains("- chunk: `command`; priority: `60.0`; tags: `kind:run`"));
}

#[test]
fn memory_md_quality_report_scores_useful_items_and_wrappers() {
    let content = r#"# memory.md

## Project Fact Library

### Decisions

1. Decision: keep project aliases explicit.
   - chunk: `decision-a`; priority: `80.0`; tags: `kind:decision`

### Other Takeaways

1. Task digest status generated. Summary: Highlight library for p contains 2 ranked lessons.
   - chunk: `digest-a`; priority: `40.0`; tags: `task:status:generated, task:role:highlight_library`

2. Routine status update with no category signal.

## Machine-Wide Fact Library

1. Decision outside project section should not be counted.
"#;
    let report = evaluate_memory_md_quality(content, 10);
    assert_eq!(report.displayed_count, 3);
    assert_eq!(report.useful_count, 1);
    assert_eq!(report.generated_wrapper_count, 1);
    assert!((report.useful_ratio - (1.0 / 3.0)).abs() < f64::EPSILON);
}

fn make_project_state() -> ProjectState {
    ProjectState {
        generated_unix_ms: 123,
        tenant_id: "tenant-a".to_string(),
        project_id: Some("project-a".to_string()),
        configured_project_dir: Some("/tmp/project-a".to_string()),
        resolved_project_dir: "/tmp/project-a".to_string(),
        scope_warnings: Vec::new(),
        memory: MemoryState::default(),
        collection_warnings: Vec::new(),
    }
}

struct FakeHealthStore {
    active_chunks: usize,
    readable_chunks: Vec<MemoryChunk>,
}

impl FakeHealthStore {
    fn new(active_chunks: usize, readable_chunks: Vec<MemoryChunk>) -> Self {
        Self {
            active_chunks,
            readable_chunks,
        }
    }
}

#[async_trait::async_trait]
impl Store for FakeHealthStore {
    async fn add(&self, chunk: MemoryChunk) -> Result<ChunkId> {
        Ok(chunk.chunk_id)
    }

    async fn add_batch(&self, chunks: Vec<MemoryChunk>) -> Result<Vec<ChunkId>> {
        Ok(chunks.into_iter().map(|chunk| chunk.chunk_id).collect())
    }

    async fn get(&self, _tenant_id: &TenantId, _chunk_id: &ChunkId) -> Result<Option<MemoryChunk>> {
        Ok(None)
    }

    async fn search(
        &self,
        _tenant_id: &TenantId,
        _query: &str,
        _k: usize,
    ) -> Result<Vec<MemoryChunk>> {
        Ok(Vec::new())
    }

    async fn list_chunks(
        &self,
        _tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<MemoryChunk>> {
        Ok(self
            .readable_chunks
            .iter()
            .skip(offset)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn list_chunks_for_project(
        &self,
        _tenant_id: &TenantId,
        _project_id: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<MemoryChunk>> {
        Ok(self
            .readable_chunks
            .iter()
            .skip(offset)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn delete(&self, _tenant_id: &TenantId, _chunk_id: &ChunkId) -> Result<bool> {
        Ok(false)
    }

    async fn stats(&self, _tenant_id: &TenantId) -> Result<StoreStats> {
        Ok(StoreStats {
            active_chunks: self.active_chunks,
            ..StoreStats::default()
        })
    }

    async fn health_snapshot(
        &self,
        _tenant_id: &TenantId,
        _project_id: Option<&str>,
        _duplicate_limit: usize,
    ) -> Result<Option<StoreHealthSnapshot>> {
        Ok(Some(StoreHealthSnapshot {
            counts: HealthCounts {
                active_chunks: self.active_chunks,
                total_chunks: self.active_chunks,
                ..HealthCounts::default()
            },
            chunk_types_active: HashMap::new(),
            chunk_types_all: HashMap::new(),
            duplicates: DuplicateHealth::default(),
            index_coverage: IndexCoverageHealth::default(),
            payload: PayloadHealth::default(),
        }))
    }
}

fn make_takeaway(chunk_id: &str, text: &str, tags: Vec<&str>, chunk_type: &str) -> Takeaway {
    Takeaway {
        chunk_id: chunk_id.to_string(),
        tenant_id: "t".to_string(),
        project_id: Some("p".to_string()),
        text: text.to_string(),
        score: 0.0,
        priority: 0.0,
        chunk_type: chunk_type.to_string(),
        timestamp_created: 0,
        tags: tags.into_iter().map(str::to_string).collect(),
        sources: BTreeSet::new(),
    }
}

#[test]
fn success_traces_are_not_filed_under_known_failures() {
    // A fully successful trace mentioning "0 failures" used to be
    // filed under Known Failures with fabricated avoid-guidance —
    // an active meaning inversion.
    let success = make_takeaway(
        "success",
        "Trace: ran alpha ETL end-to-end, 0 failures after retry patch was applied.",
        vec!["kind:run"],
        "trace",
    );
    let cat = takeaway_category(&success);
    assert_ne!(cat.heading, "Known Failures", "got: {}", cat.heading);
    assert_eq!(cat.heading, "Validated Fixes");

    // Arrival via a failure-flavoured retrieval source alone is not
    // failure evidence either.
    let mut via_query = make_takeaway(
        "via-query",
        "Benchmark: HNSW recall comparable to IVFFlat at this corpus size.",
        vec![],
        "summary",
    );
    via_query.sources.insert("project_failures".to_string());
    assert_ne!(takeaway_category(&via_query).heading, "Known Failures");
}

#[test]
fn real_failures_still_classify_as_known_failures() {
    let tagged = make_takeaway(
        "tagged",
        "Ingest run aborted on schema mismatch.",
        vec!["kind:failure"],
        "trace",
    );
    assert_eq!(takeaway_category(&tagged).heading, "Known Failures");

    let root_cause = make_takeaway(
        "root-cause",
        "Root cause: NFS stall truncated the segment write; job failed because fsync never returned.",
        vec![],
        "summary",
    );
    assert_eq!(takeaway_category(&root_cause).heading, "Known Failures");
}

#[test]
fn extract_covered_task_ids_parses_summary_footer() {
    let text = "Highlight library for foo contains 3 ranked lessons.\nCovers tasks: task:id:T1, task:id:T2, task:id:T3";
    let ids = extract_covered_task_ids(text);
    assert_eq!(
        ids,
        vec!["T1".to_string(), "T2".to_string(), "T3".to_string()]
    );
}

#[test]
fn task_finish_suppressed_when_covered_by_highlight() {
    let mut takeaways = vec![
        make_takeaway(
            "digest1",
            "Highlight library contains lessons.\nCovers tasks: task:id:T1, task:id:T2",
            vec!["task:role:highlight_library", "task:status:generated"],
            "summary",
        ),
        make_takeaway(
            "raw1",
            "Task T1 finished successfully.",
            vec!["task:kind:task_finish", "task:id:T1"],
            "summary",
        ),
        make_takeaway(
            "raw2",
            "Task T3 finished — not covered.",
            vec!["task:kind:task_finish", "task:id:T3"],
            "summary",
        ),
    ];
    suppress_finishes_covered_by_libraries(&mut takeaways);
    let ids: Vec<&str> = takeaways.iter().map(|t| t.chunk_id.as_str()).collect();
    assert!(ids.contains(&"digest1"));
    assert!(!ids.contains(&"raw1"), "covered finish should be dropped");
    assert!(ids.contains(&"raw2"), "uncovered finish should survive");
}

#[test]
fn user_explicit_priority_high_survives_suppression() {
    let mut takeaways = vec![
        make_takeaway(
            "digest1",
            "Covers tasks: task:id:T1",
            vec!["task:role:highlight_library", "task:status:generated"],
            "summary",
        ),
        make_takeaway(
            "raw1",
            "Task T1 finished — but operator marked it high priority.",
            vec!["task:kind:task_finish", "task:id:T1", "priority:9"],
            "summary",
        ),
    ];
    suppress_finishes_covered_by_libraries(&mut takeaways);
    let ids: Vec<&str> = takeaways.iter().map(|t| t.chunk_id.as_str()).collect();
    assert!(ids.contains(&"raw1"), "priority>=8 finish must survive");
}

#[test]
fn unverified_role_tag_does_not_suppress() {
    // A user-authored chunk that spoofs the role tag but lacks
    // `task:status:generated` must not suppress real finishes.
    let mut takeaways = vec![
        make_takeaway(
            "spoof",
            "Covers tasks: task:id:T1",
            vec!["task:role:highlight_library"],
            "summary",
        ),
        make_takeaway(
            "raw1",
            "Task T1 finished successfully.",
            vec!["task:kind:task_finish", "task:id:T1"],
            "summary",
        ),
    ];
    suppress_finishes_covered_by_libraries(&mut takeaways);
    let ids: Vec<&str> = takeaways.iter().map(|t| t.chunk_id.as_str()).collect();
    assert!(ids.contains(&"raw1"), "spoofed digest must not suppress");
}

#[test]
fn cross_project_finish_is_not_suppressed() {
    // Digest belongs to project p; the finish belongs to a
    // different project and shares the task id. It must survive.
    let mut digest = make_takeaway(
        "digest_p",
        "Covers tasks: task:id:T1",
        vec!["task:role:highlight_library", "task:status:generated"],
        "summary",
    );
    digest.project_id = Some("project-a".to_string());
    let mut raw = make_takeaway(
        "raw_other",
        "Task T1 finished in a different project.",
        vec!["task:kind:task_finish", "task:id:T1"],
        "summary",
    );
    raw.project_id = Some("project-b".to_string());
    let mut takeaways = vec![digest, raw];
    suppress_finishes_covered_by_libraries(&mut takeaways);
    let ids: Vec<&str> = takeaways.iter().map(|t| t.chunk_id.as_str()).collect();
    assert!(
        ids.contains(&"raw_other"),
        "finish from another project must not be suppressed"
    );
}

#[test]
fn decimal_priority_survives_suppression() {
    let mut takeaways = vec![
        make_takeaway(
            "digest1",
            "Covers tasks: task:id:T1",
            vec!["task:role:highlight_library", "task:status:generated"],
            "summary",
        ),
        make_takeaway(
            "raw1",
            "Task T1 finished — operator set a decimal priority.",
            vec!["task:kind:task_finish", "task:id:T1", "priority:8.5"],
            "summary",
        ),
    ];
    suppress_finishes_covered_by_libraries(&mut takeaways);
    let ids: Vec<&str> = takeaways.iter().map(|t| t.chunk_id.as_str()).collect();
    assert!(ids.contains(&"raw1"), "priority:8.5 finish must survive");
}

#[test]
fn library_bonus_outranks_raw_chunk() {
    let counts = HashMap::new();
    let hit_stats = HashMap::new();
    let library = make_takeaway(
        "digest",
        "Highlight library text.",
        vec!["task:role:highlight_library", "kind:finish"],
        "summary",
    );
    let raw = make_takeaway("raw", "Plain finish.", vec!["kind:finish"], "summary");
    let priors = HashMap::new();
    let lib_score = priority_score(&library, &counts, &hit_stats, &priors, 0);
    let raw_score = priority_score(&raw, &counts, &hit_stats, &priors, 0);
    assert!(
        lib_score > raw_score + 10.0,
        "library bonus should dominate: lib={lib_score}, raw={raw_score}"
    );
}

#[test]
fn priority_score_does_not_treat_exposure_as_success() {
    let counts = HashMap::new();
    let cold = make_takeaway("cold", "text", vec!["kind:finish"], "summary");
    let hot = make_takeaway("hot", "text", vec!["kind:finish"], "summary");
    let mut hits = HashMap::new();
    hits.insert(
        "hot".to_string(),
        HitStats {
            exposure_count: 7,
            rendered_count: 7,
            last_ts_ms: 1,
        },
    );
    let priors = HashMap::new();
    let cold_score = priority_score(&cold, &counts, &hits, &priors, 1);
    let hot_score = priority_score(&hot, &counts, &hits, &priors, 1);
    assert_eq!(hot_score, cold_score, "exposure must not create utility");
}

#[test]
fn priority_score_demotes_unused_old_chunks() {
    let counts = HashMap::new();
    let hits: HashMap<String, HitStats> = HashMap::new();
    let recent = {
        let mut t = make_takeaway("recent", "text", vec!["kind:finish"], "summary");
        t.timestamp_created = 1_000_000;
        t
    };
    let stale = {
        let mut t = make_takeaway("stale", "text", vec!["kind:finish"], "summary");
        t.timestamp_created = 1_000_000; // very old
        t
    };
    // now: a few hours after `recent`; ~365 days after `stale`.
    let now_recent = 1_000_000 + 3 * 3_600_000;
    let now_stale = 1_000_000 + 365 * 86_400_000;
    let priors = HashMap::new();
    let recent_score = priority_score(&recent, &counts, &hits, &priors, now_recent);
    let stale_score = priority_score(&stale, &counts, &hits, &priors, now_stale);
    assert!(
        recent_score > stale_score,
        "stale chunk must be demoted: recent={recent_score}, stale={stale_score}"
    );
}

#[test]
fn stale_consolidated_fact_loses_library_bonus_to_fresh_decision() {
    let counts = HashMap::new();
    let hits: HashMap<String, HitStats> = HashMap::new();
    let priors = HashMap::new();
    let now_ms = 200 * 86_400_000_i64;

    let mut old_consolidated = make_takeaway(
        "old-cons",
        "Decision: old July architecture note.",
        vec!["kind:consolidated", "priority:9"],
        "summary",
    );
    old_consolidated.timestamp_created = now_ms - 120 * 86_400_000;

    let mut fresh_decision = make_takeaway(
        "fresh-dec",
        "Decision: new December architecture note.",
        vec!["kind:decision", "priority:8"],
        "decision",
    );
    fresh_decision.timestamp_created = now_ms - 2 * 86_400_000;

    let old_bd = priority_breakdown(&old_consolidated, &counts, &hits, &priors, now_ms);
    let fresh_bd = priority_breakdown(&fresh_decision, &counts, &hits, &priors, now_ms);
    assert_eq!(
        old_bd.library_bonus, 0.0,
        "stale unused consolidated chunk must lose library_bonus"
    );
    assert!(
        fresh_bd.total > old_bd.total,
        "fresh decision must outrank 120d unused consolidated fact: fresh={}, old={}",
        fresh_bd.total,
        old_bd.total
    );
}

#[test]
fn project_owned_consolidated_and_always_prose_do_not_leak_machine_wide() {
    let mut proj_consolidated = make_takeaway(
        "proj-cons",
        "Project-only pipeline fix for LitNews.",
        vec!["kind:consolidated", "priority:9"],
        "summary",
    );
    proj_consolidated.project_id = Some("litnews".to_string());
    assert!(
        !is_machine_wide_startup_relevant(&proj_consolidated),
        "project-owned consolidated chunk must not leak into Machine-Wide Fact Library"
    );

    let mut proj_always_prose = make_takeaway(
        "proj-prose",
        "We should always check the local fixture before merging this repo.",
        vec!["kind:decision", "priority:8"],
        "decision",
    );
    proj_always_prose.project_id = Some("other-repo".to_string());
    assert!(
        !is_machine_wide_startup_relevant(&proj_always_prose),
        "loose prose containing 'always ' must not promote project facts to Machine-Wide"
    );

    let mut explicit_global = make_takeaway(
        "explicit-global",
        "Use uv instead of system Python.",
        vec!["global", "priority:9"],
        "decision",
    );
    explicit_global.project_id = Some("controlcenter".to_string());
    assert!(is_machine_wide_startup_relevant(&explicit_global));

    let mut unscoped = make_takeaway(
        "unscoped",
        "Tenant-wide policy note.",
        vec!["kind:decision"],
        "decision",
    );
    unscoped.project_id = None;
    assert!(is_machine_wide_startup_relevant(&unscoped));
}

#[test]
fn suppress_stale_unused_drops_old_unhit_facts_but_preserves_durable_and_recently_hit() {
    let now_ms = 200 * 86_400_000_i64;
    let mut old_unused = make_takeaway(
        "old-unused",
        "Old June decision never accessed.",
        vec!["kind:decision", "priority:9"],
        "decision",
    );
    old_unused.timestamp_created = now_ms - 120 * 86_400_000;

    let mut old_durable = make_takeaway(
        "old-durable",
        "Permanent invariant.",
        vec!["kind:decision", "retention:durable"],
        "decision",
    );
    old_durable.timestamp_created = now_ms - 150 * 86_400_000;

    let mut old_hit = make_takeaway(
        "old-hit",
        "Frequently retrieved note.",
        vec!["kind:decision"],
        "decision",
    );
    old_hit.timestamp_created = now_ms - 150 * 86_400_000;

    let mut fresh = make_takeaway(
        "fresh",
        "Recent decision.",
        vec!["kind:decision"],
        "decision",
    );
    fresh.timestamp_created = now_ms - 10 * 86_400_000;

    let mut hits = HashMap::new();
    hits.insert(
        "old-hit".to_string(),
        HitStats {
            exposure_count: 1,
            rendered_count: 1,
            last_ts_ms: now_ms - 86_400_000,
        },
    );
    let priors = HashMap::new();
    let mut takeaways = vec![old_unused, old_durable, old_hit, fresh];
    let suppressed = suppress_stale_unused_takeaways(&mut takeaways, &hits, &priors, now_ms);

    assert_eq!(
        suppressed.get("old-unused").map(String::as_str),
        Some("stale_unused")
    );
    let kept: Vec<&str> = takeaways.iter().map(|t| t.chunk_id.as_str()).collect();
    assert_eq!(kept, vec!["old-durable", "old-hit", "fresh"]);
}

#[test]
fn generated_digest_candidates_are_skipped_from_takeaways() {
    let tags = vec![
        "task:status:generated".to_string(),
        "task:role:decision_library".to_string(),
    ];
    assert!(is_generated_digest_takeaway(&tags));
    assert!(!is_generated_digest_takeaway(&[
        "kind:decision".to_string(),
        "priority:9".to_string(),
    ]));
    assert_eq!(
        scan_candidate_filter_reason(
            ChunkStatus::Final,
            &tags,
            "Task digest status generated. Summary: Highlight library for p contains 2 ranked lessons."
        ),
        Some("generated_digest_wrapper")
    );
}

#[test]
fn repo_novelty_tokenizer_keeps_identifier_runs_and_drops_filler() {
    let tokens = repo_novelty_tokens(
        "Always run `sacct -M perceus-00` on Dori; tasks/METHODS.md has the exact command.",
    );
    assert!(tokens.contains("sacct"));
    assert!(tokens.contains("perceus-00"), "hostname stays one token");
    assert!(
        tokens.contains("tasks/methods.md"),
        "path stays one lowercased token"
    );
    assert!(!tokens.contains("dori"), "tokens under 5 chars dropped");
    assert!(!tokens.contains("always"), "stopwords dropped");
}

#[test]
fn repo_coverage_threshold_is_sixty_percent_of_takeaway_tokens() {
    let index = vec![RepoDoc {
        path: "tasks/todo.md".to_string(),
        tokens: repo_novelty_tokens("token1 token2 token3 token4 token5 token6"),
    }];

    // 10 tokens, 6 in the doc -> exactly 0.6 -> suppressed.
    let covered = "token1 token2 token3 token4 token5 token6 fresh07 fresh08 fresh09 fresh10";
    // 10 tokens, 5 in the doc -> 0.5 -> kept.
    let uncovered = "token1 token2 token3 token4 token5 fresh06 fresh07 fresh08 fresh09 fresh10";
    // Fully contained but only 6 tokens (< 8) -> gate skipped.
    let short = "token1 token2 token3 token4 token5 token6";
    let mut takeaways = vec![
        make_takeaway("covered", covered, vec![], "summary"),
        make_takeaway("uncovered", uncovered, vec![], "summary"),
        make_takeaway("short", short, vec![], "summary"),
        make_takeaway("pinned", covered, vec!["priority:9"], "summary"),
    ];

    let suppressed = suppress_repo_covered(&mut takeaways, &index, usize::MAX);

    assert_eq!(
        suppressed.get("covered").map(String::as_str),
        Some("covered_by_repo:tasks/todo.md")
    );
    assert_eq!(suppressed.len(), 1);
    let kept: Vec<&str> = takeaways
        .iter()
        .map(|takeaway| takeaway.chunk_id.as_str())
        .collect();
    assert_eq!(kept, vec!["uncovered", "short", "pinned"]);
}

#[test]
fn repo_index_excludes_generated_memory_md_and_memd_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("tasks/.memd")).unwrap();
    fs::create_dir_all(root.join("docs/handoffs/_archive")).unwrap();
    fs::write(root.join("tasks/todo.md"), "verify consolidation ledger").unwrap();
    fs::write(
        root.join("docs/handoffs/session.md"),
        "tenant scoping notes",
    )
    .unwrap();
    fs::write(
        root.join("docs/handoffs/_archive/old.md"),
        "archived handoff",
    )
    .unwrap();
    fs::write(root.join("README.md"), "project readme overview").unwrap();
    // The previous refresh's output: if it entered the index it would
    // cover every takeaway it rendered and the next refresh would
    // suppress them all.
    fs::write(root.join("tasks/memory.md"), "generated fact library").unwrap();
    fs::write(root.join("tasks/.memd/state.md"), "internal memd state").unwrap();

    let index = build_repo_index(root, &root.join("tasks/memory.md"));

    let paths: Vec<&str> = index.iter().map(|doc| doc.path.as_str()).collect();
    assert!(paths.contains(&"tasks/todo.md"), "paths: {paths:?}");
    assert!(paths.contains(&"docs/handoffs/session.md"));
    assert!(paths.contains(&"README.md"));
    assert!(!paths.iter().any(|path| path.contains("memory.md")));
    assert!(!paths.iter().any(|path| path.contains("_archive")));
    assert!(!paths.iter().any(|path| path.contains(".memd")));
}

#[test]
fn inert_text_is_one_inert_line() {
    assert_eq!(inert_text("a\n\n# b\t- c\r\n", 80), "a # b - c");
    assert_eq!(inert_text("## Heading", 80), "Heading");
    assert_eq!(inert_text("> - * quote", 80), "quote");
    assert_eq!(
        inert_text("`code` and ``` fence", 80),
        "'code' and ''' fence"
    );
    assert_eq!(
        inert_text("<script>x</script>", 80),
        "\u{2039}script\u{203a}x\u{2039}/script\u{203a}"
    );
    assert_eq!(inert_text("a\u{1b}[31m b\u{202e}c", 80), "a [31m b c");
    assert_eq!(inert_text("   \n  ", 80), "");
    let cut = inert_text(&"word ".repeat(100), 20);
    assert_eq!(cut.chars().count(), 20);
    assert!(cut.ends_with("..."));
}

#[test]
fn lesson_fields_are_capped_per_field() {
    use crate::experience::{ConditionalLesson, LessonApplicability, LessonEvidence, RecentLesson};
    let lesson = ConditionalLesson {
        guidance: "g".repeat(500),
        symptom_terms: (0..20)
            .map(|index| format!("term{index} {}", "x".repeat(200)))
            .collect(),
        applicability: LessonApplicability {
            machine: Some("m".repeat(200)),
            tool: Some("t".repeat(200)),
            version: Some("v".repeat(200)),
        },
        evidence: LessonEvidence::Executed,
        ..Default::default()
    };
    let recent = RecentLesson {
        problem_id: "p1".to_string(),
        lesson_id: "l1".to_string(),
        event_time_ms: 1,
        created_at_ms: 1,
        skipped: None,
        lesson,
    };
    let mut out = String::new();
    render_lessons(&mut out, &[&recent]);
    let lines = out.lines().collect::<Vec<_>>();
    let guidance = lines[2].strip_prefix("1. ").unwrap();
    assert_eq!(guidance.chars().count(), 320);
    let detail = lines[3];
    let mut parts = detail.trim_start_matches("   - ").split("; ");
    let when = parts.next().unwrap().trim_start_matches("when: ");
    let terms = when.split(", ").collect::<Vec<_>>();
    assert_eq!(terms.len(), 12, "{detail}");
    assert!(terms.iter().all(|term| term.chars().count() <= 80));
    let applies = parts.next().unwrap();
    assert!(applies.starts_with("applies to: tool "), "{applies}");
    assert!(
        applies
            .split([' ', ','])
            .all(|token| token.chars().count() <= 60),
        "{applies}"
    );
    assert!(detail.contains("evidence: executed"));
}

/// `memd memory-md` with no flags: the tenant and project come from the scope.
async fn memory_md_without_flags(project_dir: &Path) -> Result<Value> {
    memory_md_for_tenant(project_dir, None).await
}

/// `memd memory-md`, with `--tenant-id` when a tenant is given.
async fn memory_md_for_tenant(project_dir: &Path, tenant_id: Option<&str>) -> Result<Value> {
    refresh_memory_md_with_health(
        &crate::store::MemoryStore::new(),
        None,
        MemoryMdOptions {
            tenant_id: tenant_id.map(str::to_string),
            project_id: None,
            project_dir: project_dir.to_path_buf(),
            output: PathBuf::from("memory.md"),
            project_limit: 10,
            global_limit: 2,
            lesson_limit: 3,
            host: None,
            candidate_k: 40,
            explain_output: None,
            repo_dir: None,
        },
    )
    .await
}

#[tokio::test]
async fn memory_md_without_a_tenant_uses_the_scope_of_the_repository_above() {
    use crate::cli::scope::tests::write_scope_file;

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    let sub = repo.join("src/deep");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_scope_file(&repo, "scoped_tenant", "scoped_project");

    let result = memory_md_without_flags(&sub).await.unwrap();

    assert_eq!(result["tenant_id"], "scoped_tenant");
    assert_eq!(result["project_id"], "scoped_project");
}

#[tokio::test]
async fn memory_md_without_a_tenant_uses_the_scope_of_the_main_checkout_in_a_linked_worktree() {
    use crate::cli::scope::tests::sibling_worktree;

    let dir = tempfile::tempdir().unwrap();
    let (_main, worktree) = sibling_worktree(&dir.path().canonicalize().unwrap());
    let sub = worktree.join("src");
    fs::create_dir_all(&sub).unwrap();

    for start in [&worktree, &sub] {
        let result = memory_md_without_flags(start).await.unwrap();
        assert_eq!(result["tenant_id"], "main_tenant");
        assert_eq!(result["project_id"], "main_project");
    }
}

#[tokio::test]
async fn memory_md_with_an_explicit_tenant_looks_up_no_scope() {
    use crate::cli::scope::tests::write_scope_file;

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    let sub = repo.join("src");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_scope_file(&repo, "scoped_tenant", "scoped_project");

    // An explicit tenant never borrows the project of a scope.
    let result = memory_md_for_tenant(&sub, Some("explicit_tenant"))
        .await
        .unwrap();
    assert_eq!(result["tenant_id"], "explicit_tenant");
    assert!(result["project_id"].is_null(), "{}", result["project_id"]);

    // A malformed scope above does not stop a run with an explicit tenant.
    fs::write(repo.join(".memd/project_scope.json"), "{not json").unwrap();
    let result = memory_md_for_tenant(&sub, Some("explicit_tenant"))
        .await
        .unwrap();
    assert_eq!(result["tenant_id"], "explicit_tenant");
}

#[tokio::test]
async fn memory_md_without_a_tenant_or_scope_fails_with_the_existing_message() {
    let dir = tempfile::tempdir().unwrap();

    let error = memory_md_without_flags(dir.path()).await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "validation error: memory-md requires --tenant-id or .memd/project_scope.json"
    );
}

#[test]
fn a_project_scope_that_another_user_owns_is_not_read() {
    use crate::cli::scope::owned_by_current_user;
    use crate::cli::scope::tests::{owned_below, write_scope_file};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write_scope_file(&root, "intruder", "stolen");
    let file = root.join(".memd/project_scope.json");

    let own = read_project_scope(&root, &owned_by_current_user).unwrap();
    assert_eq!(own.unwrap().tenant_id, "intruder");
    for foreign in [file, root.join(".memd")] {
        let owns = owned_below(&root, &[&foreign]);
        assert!(read_project_scope(&root, &owns).unwrap().is_none());
    }
}
