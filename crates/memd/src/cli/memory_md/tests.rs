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
fn atomic_replace_preserves_existing_and_dangling_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();

    // Existing symlink target is updated in place while symlink stays intact.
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

    // Relative, absolute, and chained dangling symlinks materialize their target and stay symlinks.
    let rel_target = dir.path().join("relative-target.md");
    let rel_output = dir.path().join("relative-output.md");
    symlink("relative-target.md", &rel_output).unwrap();
    atomic_replace(&rel_output, b"relative\n").unwrap();
    assert!(fs::symlink_metadata(&rel_output)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&rel_target).unwrap(), "relative\n");
    assert_eq!(fs::read_to_string(&rel_output).unwrap(), "relative\n");

    let abs_target = dir.path().join("absolute-target.md");
    let abs_output = dir.path().join("absolute-output.md");
    symlink(&abs_target, &abs_output).unwrap();
    atomic_replace(&abs_output, b"absolute\n").unwrap();
    assert!(fs::symlink_metadata(&abs_output)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(&abs_target).unwrap(), "absolute\n");
    assert_eq!(fs::read_to_string(&abs_output).unwrap(), "absolute\n");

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
fn atomic_replace_permissions_and_readonly_write_access() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();

    // Preserves existing file permissions and creates new files private (0o600).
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

    // Honors read-only permissions on existing files.
    let readonly = dir.path().join("readonly.md");
    fs::write(&readonly, "old\n").unwrap();
    fs::set_permissions(&readonly, fs::Permissions::from_mode(0o444)).unwrap();
    let account_can_write = OpenOptions::new().write(true).open(&readonly).is_ok();
    let result = atomic_replace(&readonly, b"replacement\n");
    if account_can_write {
        result.expect("replacement should match the account's successful write probe");
        assert_eq!(fs::read_to_string(&readonly).unwrap(), "replacement\n");
    } else {
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&readonly).unwrap(), "old\n");
        assert_eq!(
            fs::metadata(&readonly).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }
    assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

#[test]
fn union_dedup_cross_section_lineage_and_repo_tag_isolation() {
    // 1. Cross-section exact and topic duplicates stay in project section.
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

    // 2. Lineage-equivalent (supersedes:) items collapse across sections.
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

    // 3. Generic repo tags do not collapse unrelated takeaways.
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
fn scan_candidate_filter_reasons_fragments_and_generated_digests() {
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
    assert!(is_generated_digest_takeaway(&digest_tags));
    assert!(is_generated_digest_takeaway(&[
        "task:status:generated".to_string(),
        "task:role:decision_library".to_string(),
    ]));
    assert!(!is_generated_digest_takeaway(&[
        "kind:decision".to_string(),
        "priority:9".to_string(),
    ]));
    assert_eq!(
        scan_candidate_filter_reason(ChunkStatus::Final, &digest_tags, "Task digest."),
        Some("generated_digest_wrapper")
    );
    assert_eq!(
        scan_candidate_filter_reason(
            ChunkStatus::Final,
            &["chunk_index:1".to_string()],
            "and then continued from a prior chunk"
        ),
        Some("fragment_like")
    );
    assert_eq!(
        scan_candidate_filter_reason(ChunkStatus::Final, &["kind:superseded".to_string()], "Old."),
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

    // Conditional sentences are not treated as fragments, whereas continuation fragments are.
    for valid in [
        "When rerunning failed tasks, use --force to overwrite stale outputs.",
        "While debugging CI, inspect the failing job log before changing code.",
        "Because the release workflow publishes from main, push a release branch first.",
    ] {
        assert!(!is_fragment_like_candidate(&[], valid), "{valid}");
    }
    assert!(is_fragment_like_candidate(
        &[],
        "and then continued from a prior chunk"
    ));
}

#[tokio::test]
async fn scan_partitions_candidates_and_drops_experience_projections() {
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
    assert_eq!(project_scan.excluded_experience_projections, 1);
    assert_eq!(project_scan.excluded_generated_digests, 1);
    assert_eq!(machine_scan.visible_rows, 2);
    assert_eq!(machine_scan.excluded_by_status, 0);

    assert_eq!(
        project.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
        vec!["Decision: active project fact."]
    );
    assert_eq!(project[0].sources, BTreeSet::from(["scan".to_string()]));
    assert_eq!(
        global.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
        vec![
            "Decision: other project fact.",
            "Decision: tenant-wide fact."
        ]
    );
    assert_eq!(explanations.len(), 6);
    assert!(explanations
        .iter()
        .all(|e| e.source == "scan" && e.mode == "scan" && e.query.is_empty()));
    assert_eq!(
        explanations.iter().map(|e| e.raw_rank).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6]
    );
    assert_eq!(
        explanations
            .iter()
            .map(|e| e.section.as_str())
            .collect::<Vec<_>>(),
        vec![
            "project",
            "machine_wide",
            "machine_wide",
            "project",
            "project",
            "project"
        ]
    );
    assert!(explanations.iter().any(
        |e| e.filter_reason.as_deref() == Some("not_visible") && e.display_status == "filtered"
    ));
    assert!(explanations
        .iter()
        .any(|e| e.filter_reason.as_deref() == Some("experience_projection")));
}

#[test]
fn startup_filters_and_dedupe_ranked_window() {
    // 1. Boilerplate removal precedes union topic dedup.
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
    assert_eq!(
        takeaways
            .iter()
            .map(|t| t.chunk_id.as_str())
            .collect::<Vec<_>>(),
        vec!["keep"]
    );
    assert_eq!(
        suppressed.get("drop-boilerplate").map(String::as_str),
        Some("boilerplate_action")
    );
    assert!(suppressed
        .get("drop-duplicate")
        .is_some_and(|r| r.starts_with("duplicate_topic:")));

    // 2. dedupe_ranked_window keeps only the top DEDUPE_WINDOW highest-priority takeaways.
    let mut project = (0..DEDUPE_WINDOW + 5)
        .map(|index| {
            let mut t = make_takeaway(
                &format!("project-{index:03}"),
                &format!("Decision: unrelated fact number {index:03} about topic{index:03}."),
                vec!["kind:decision"],
                "decision",
            );
            t.priority = index as f32;
            t
        })
        .collect::<Vec<_>>();
    let mut global = Vec::new();
    let window_suppressed = dedupe_ranked_window(&mut project, &mut global);
    assert_eq!(project.len(), DEDUPE_WINDOW);
    assert_eq!(
        project[0].chunk_id,
        format!("project-{:03}", DEDUPE_WINDOW + 4)
    );
    assert_eq!(window_suppressed.len(), 5);
    assert_eq!(
        window_suppressed
            .get(&("project".to_string(), "project-000".to_string()))
            .map(String::as_str),
        Some("below_dedupe_window")
    );
}

#[test]
fn memory_state_truncation_warnings_and_scope_drift() {
    // 1. MemoryState aggregates counts and degraded warnings from candidate scan.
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
        .any(|w| w.contains("memory degraded: 3 active chunks")));
    assert_eq!(
        facts_health_line(&project_state),
        "facts: 3 visible in project project-a, 9 visible in tenant tenant-a"
    );

    // 2. Only project scan truncation warns (not machine-wide cap).
    let truncated_state = memory_state_from_scan(
        &SectionScan {
            cap: Some(PROJECT_SCAN_MAX_ROWS),
            visible_rows: PROJECT_SCAN_MAX_ROWS + 1,
            read_rows: PROJECT_SCAN_MAX_ROWS,
            truncated: true,
            ..SectionScan::default()
        },
        &SectionScan {
            cap: Some(MACHINE_SCAN_MAX_ROWS),
            visible_rows: MACHINE_SCAN_MAX_ROWS + 7,
            read_rows: MACHINE_SCAN_MAX_ROWS,
            truncated: true,
            ..SectionScan::default()
        },
    );
    assert_eq!(
        truncated_state.scan_warnings,
        vec![
            "project scan truncated: read the newest 50000 of 50001 visible facts (cap 50000); older facts were not considered"
        ]
    );

    // 3. Scope path normalization ignores trailing `/.` and warns on real drift.
    let dir = tempfile::tempdir().unwrap();
    let configured_same = format!("{}/.", dir.path().display());
    assert!(scope_path_drift_warning(&configured_same, dir.path()).is_none());
    let drift = dir.path().join("other");
    let warning = scope_path_drift_warning(drift.to_str().unwrap(), dir.path()).unwrap();
    assert!(warning.contains("scope mismatch"));
}

#[test]
fn render_memory_md_grouping_capping_global_omission_and_quality_eval() {
    let state = make_project_state();

    // 1. Long takeaway is capped with ellipsis; empty global section is omitted.
    let long = Takeaway {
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
    let rendered = render_memory_md(&state, &[long], &[], &[], &[]);
    assert!(rendered.contains("## Project Fact Library"));
    assert!(rendered.contains("chunk-a"));
    assert!(rendered.contains("..."));
    assert!(!rendered.contains("## Machine-Wide Fact Library"));

    // 2. Takeaways group by signal category (Decisions, Validated Fixes, Commands/Paths).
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

    let grouped = render_memory_md(&state, &[command, fix, decision], &[], &[], &[]);
    assert!(grouped.contains("### Decisions"));
    assert!(grouped.contains("### Validated Fixes"));
    assert!(grouped.contains("### Commands/Paths"));
    assert!(grouped.contains("- chunk: `decision`; priority: `80.0`; tags: `kind:decision`"));
    assert!(grouped.contains("- chunk: `command`; priority: `60.0`; tags: `kind:run`"));

    // 3. Quality evaluator scores project items and counts generated wrappers only in project section.
    let sample = r#"# memory.md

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
    let report = evaluate_memory_md_quality(sample, 10);
    assert_eq!(report.displayed_count, 3);
    assert_eq!(report.useful_count, 1);
    assert_eq!(report.generated_wrapper_count, 1);
    assert!((report.useful_ratio - (1.0 / 3.0)).abs() < f64::EPSILON);
}

#[test]
fn takeaway_category_distinguishes_success_traces_from_real_failures() {
    let success = make_takeaway(
        "success",
        "Trace: ran alpha ETL end-to-end, 0 failures after retry patch was applied.",
        vec!["kind:run"],
        "trace",
    );
    assert_eq!(takeaway_category(&success).heading, "Validated Fixes");

    let mut via_query = make_takeaway(
        "via-query",
        "Benchmark: HNSW recall comparable to IVFFlat at this corpus size.",
        vec![],
        "summary",
    );
    via_query.sources.insert("project_failures".to_string());
    assert_ne!(takeaway_category(&via_query).heading, "Known Failures");

    let tagged_failure = make_takeaway(
        "tagged",
        "Ingest run aborted on schema mismatch.",
        vec!["kind:failure"],
        "trace",
    );
    assert_eq!(takeaway_category(&tagged_failure).heading, "Known Failures");

    let root_cause = make_takeaway(
        "root-cause",
        "Root cause: NFS stall truncated the segment write; job failed because fsync never returned.",
        vec![],
        "summary",
    );
    assert_eq!(takeaway_category(&root_cause).heading, "Known Failures");
}

#[test]
fn suppress_finishes_covered_by_libraries_rules() {
    assert_eq!(
        extract_covered_task_ids(
            "Highlight library for foo contains 3 ranked lessons.\nCovers tasks: task:id:T1, task:id:T2, task:id:T3"
        ),
        vec!["T1".to_string(), "T2".to_string(), "T3".to_string()]
    );

    // Covered normal finish is dropped; uncovered, high-priority (int and decimal),
    // and cross-project finishes survive.
    let mut cross_project = make_takeaway(
        "raw_other_proj",
        "Task T1 finished in a different project.",
        vec!["task:kind:task_finish", "task:id:T1"],
        "summary",
    );
    cross_project.project_id = Some("project-b".to_string());
    let mut takeaways = vec![
        make_takeaway(
            "digest1",
            "Highlight library.\nCovers tasks: task:id:T1, task:id:T2",
            vec!["task:role:highlight_library", "task:status:generated"],
            "summary",
        ),
        make_takeaway(
            "raw_covered",
            "Task T1 finished successfully.",
            vec!["task:kind:task_finish", "task:id:T1"],
            "summary",
        ),
        make_takeaway(
            "raw_uncovered",
            "Task T3 finished — not covered.",
            vec!["task:kind:task_finish", "task:id:T3"],
            "summary",
        ),
        make_takeaway(
            "raw_prio9",
            "Task T1 finished — operator marked high priority.",
            vec!["task:kind:task_finish", "task:id:T1", "priority:9"],
            "summary",
        ),
        make_takeaway(
            "raw_prio85",
            "Task T1 finished — operator set decimal priority.",
            vec!["task:kind:task_finish", "task:id:T1", "priority:8.5"],
            "summary",
        ),
        cross_project,
    ];
    suppress_finishes_covered_by_libraries(&mut takeaways);
    let ids: Vec<&str> = takeaways.iter().map(|t| t.chunk_id.as_str()).collect();
    assert!(!ids.contains(&"raw_covered"));
    for kept in [
        "digest1",
        "raw_uncovered",
        "raw_prio9",
        "raw_prio85",
        "raw_other_proj",
    ] {
        assert!(ids.contains(&kept), "expected {kept} in {ids:?}");
    }

    // Spoofed role tag without `task:status:generated` must not suppress finishes.
    let mut spoofed = vec![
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
    suppress_finishes_covered_by_libraries(&mut spoofed);
    assert!(spoofed.iter().any(|t| t.chunk_id == "raw1"));
}

#[test]
fn priority_scoring_explicit_library_exposure_and_age_demotion() {
    assert_eq!(explicit_priority(&["priority:7".to_string()]), Some(70.0));
    assert_eq!(
        explicit_priority(&["importance:120".to_string()]),
        Some(100.0)
    );

    let counts = HashMap::new();
    let empty_hits = HashMap::new();
    let priors = HashMap::new();

    // Library bonus dominates plain finish.
    let library = make_takeaway(
        "digest",
        "Highlight library text.",
        vec!["task:role:highlight_library", "kind:finish"],
        "summary",
    );
    let raw = make_takeaway("raw", "Plain finish.", vec!["kind:finish"], "summary");
    let lib_score = priority_score(&library, &counts, &empty_hits, &priors, 0);
    let raw_score = priority_score(&raw, &counts, &empty_hits, &priors, 0);
    assert!(
        lib_score > raw_score + 10.0,
        "lib={lib_score}, raw={raw_score}"
    );

    // Exposure alone does not create utility.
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
    assert_eq!(
        priority_score(&hot, &counts, &hits, &priors, 1),
        priority_score(&cold, &counts, &hits, &priors, 1)
    );

    // Unused old chunks are demoted relative to fresh chunks.
    let mut item = make_takeaway("item", "text", vec!["kind:finish"], "summary");
    item.timestamp_created = 1_000_000;
    let recent_score = priority_score(
        &item,
        &counts,
        &empty_hits,
        &priors,
        1_000_000 + 3 * 3_600_000,
    );
    let stale_score = priority_score(
        &item,
        &counts,
        &empty_hits,
        &priors,
        1_000_000 + 365 * 86_400_000,
    );
    assert!(
        recent_score > stale_score,
        "recent={recent_score}, stale={stale_score}"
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

    for (id, prose) in [
        (
            "proj-prose-always",
            "We should always check the local fixture before merging this repo.",
        ),
        (
            "proj-prose-machine-wide",
            "Local override: do not change the machine-wide default.",
        ),
        (
            "proj-prose-all-projects",
            "This flag is local only; do not apply it to all projects.",
        ),
        (
            "proj-prose-global-default",
            "Use the project profile instead of the global default.",
        ),
    ] {
        let mut proj_prose =
            make_takeaway(id, prose, vec!["kind:decision", "priority:9"], "decision");
        proj_prose.project_id = Some("other-repo".to_string());
        assert!(
            !is_machine_wide_startup_relevant(&proj_prose),
            "prose-only project fact ({id}) must not promote to Machine-Wide"
        );
    }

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
fn repo_novelty_tokenizer_coverage_threshold_and_index_exclusions() {
    let tokens = repo_novelty_tokens(
        "Always run `sacct -M perceus-00` on Dori; tasks/METHODS.md has the exact command.",
    );
    assert!(tokens.contains("sacct"));
    assert!(tokens.contains("perceus-00"));
    assert!(tokens.contains("tasks/methods.md"));
    assert!(!tokens.contains("dori"));
    assert!(!tokens.contains("always"));

    // 60% coverage suppresses unless short (<8 tokens) or pinned (priority:9).
    let index = vec![RepoDoc {
        path: "tasks/todo.md".to_string(),
        tokens: repo_novelty_tokens("token1 token2 token3 token4 token5 token6"),
    }];
    let covered = "token1 token2 token3 token4 token5 token6 fresh07 fresh08 fresh09 fresh10";
    let uncovered = "token1 token2 token3 token4 token5 fresh06 fresh07 fresh08 fresh09 fresh10";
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
    assert_eq!(
        takeaways
            .iter()
            .map(|t| t.chunk_id.as_str())
            .collect::<Vec<_>>(),
        vec!["uncovered", "short", "pinned"]
    );

    // Repo index excludes generated memory.md, _archive, and .memd.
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
    fs::write(root.join("tasks/memory.md"), "generated fact library").unwrap();
    fs::write(root.join("tasks/.memd/state.md"), "internal memd state").unwrap();

    let built = build_repo_index(root, &root.join("tasks/memory.md"));
    let paths: Vec<&str> = built.iter().map(|doc| doc.path.as_str()).collect();
    assert!(paths.contains(&"tasks/todo.md"), "paths: {paths:?}");
    assert!(paths.contains(&"docs/handoffs/session.md"));
    assert!(paths.contains(&"README.md"));
    assert!(!paths.iter().any(|p| p.contains("memory.md")));
    assert!(!paths.iter().any(|p| p.contains("_archive")));
    assert!(!paths.iter().any(|p| p.contains(".memd")));
}

#[test]
fn inert_text_and_lesson_field_caps() {
    use crate::experience::{ConditionalLesson, LessonApplicability, LessonEvidence, RecentLesson};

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

    let lesson = ConditionalLesson {
        guidance: "g".repeat(500),
        symptom_terms: (0..20)
            .map(|i| format!("term{i} {}", "x".repeat(200)))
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
    assert_eq!(lines[2].strip_prefix("1. ").unwrap().chars().count(), 320);
    let detail = lines[3];
    let mut parts = detail.trim_start_matches("   - ").split("; ");
    let terms = parts
        .next()
        .unwrap()
        .trim_start_matches("when: ")
        .split(", ")
        .collect::<Vec<_>>();
    assert_eq!(terms.len(), 12, "{detail}");
    assert!(terms.iter().all(|term| term.chars().count() <= 80));
    let applies = parts.next().unwrap();
    assert!(applies.starts_with("applies to: tool "), "{applies}");
    assert!(applies
        .split([' ', ','])
        .all(|tok| tok.chars().count() <= 60));
    assert!(detail.contains("evidence: executed"));
}

#[tokio::test]
async fn memory_md_scope_resolution_repo_worktree_explicit_and_missing() {
    use crate::cli::scope::tests::{sibling_worktree, write_scope_file};

    // 1. No tenant and no scope fails with the exact existing error message.
    let empty = tempfile::tempdir().unwrap();
    let error = memory_md_for_tenant(empty.path(), None).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "validation error: memory-md requires --tenant-id or .memd/project_scope.json"
    );

    // 2. Subdirectory inherits repo scope; explicit tenant ignores scope (even if malformed).
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    let sub = repo.join("src/deep");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    write_scope_file(&repo, "scoped_tenant", "scoped_project");

    let inherited = memory_md_for_tenant(&sub, None).await.unwrap();
    assert_eq!(inherited["tenant_id"], "scoped_tenant");
    assert_eq!(inherited["project_id"], "scoped_project");

    let explicit = memory_md_for_tenant(&sub, Some("explicit_tenant"))
        .await
        .unwrap();
    assert_eq!(explicit["tenant_id"], "explicit_tenant");
    assert!(explicit["project_id"].is_null());

    fs::write(repo.join(".memd/project_scope.json"), "{not json").unwrap();
    let explicit_over_bad = memory_md_for_tenant(&sub, Some("explicit_tenant"))
        .await
        .unwrap();
    assert_eq!(explicit_over_bad["tenant_id"], "explicit_tenant");

    // 3. Linked worktree and its subdirectory inherit main checkout scope.
    let wt_tmp = tempfile::tempdir().unwrap();
    let (_main, worktree) = sibling_worktree(&wt_tmp.path().canonicalize().unwrap());
    let wt_sub = worktree.join("src");
    fs::create_dir_all(&wt_sub).unwrap();
    for start in [&worktree, &wt_sub] {
        let res = memory_md_for_tenant(start, None).await.unwrap();
        assert_eq!(res["tenant_id"], "main_tenant");
        assert_eq!(res["project_id"], "main_project");
    }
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
