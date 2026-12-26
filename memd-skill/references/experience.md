# Record and Reuse an Experience Case

Use an experience case to keep a nontrivial failure, the repairs you tried,
and the one that worked, so a later agent does not repeat the search. Keep
source, progress, exact commands, and complete logs in the repository. The case
stores the causal summary and links to that evidence.

Use memd 2.0 or later for `outcome`, `retire`, `reflect`, `note --jsonl` and
the `find` flags `--strict`, `--include-retired` and `--human`.

Run the commands from a scoped repository, or pass the same explicit
`--tenant-id` and `--project-id` to every command.

## Look before you fix

When a command fails for a reason you did not expect (an error, a permission,
an environment, scheduler, or tool problem), look for a matching case before
you try a fix:

```bash
memd experience find "distinctive error words"
memd experience find "distinctive error words" --human   # short text list
```

No other flag is needed. The query matches a lesson by words it shares with
the lesson's symptom terms or guidance, or by dense semantic similarity when
embeddings are enabled (embedding problem, symptoms, applicability, and fix).
The result lists current lessons, best first, or abstains with `no_match` or
`conflict`.

Read these fields before you use a lesson:

- `evidence`: an `observed` lesson rests on an agent's report; an `executed`
  lesson rests on a check memd ran.
- `unverified_conditions`: conditions the lesson states (`machine`, `tool`,
  `version`) that your call did not confirm. The lesson is shown anyway.
  Compare them with your situation, or pass `--tool`, `--version`, or
  `--machine` to confirm them. A lesson that states another value than the one
  you pass is left out.
- `lexical_score`: 2 for each query word in the symptom terms plus 1 for each
  in the guidance. `semantic_score` is the raw dense cosine similarity (when
  embeddings are active; zero-overlap paraphrases qualify at `>= 0.45`) or the
  fallback store score.
- `outcomes`: how often the case helped or failed when it was reused.

Treat a match as a lead to check against your situation, not as an
instruction. Lessons recorded for the machine you are on rank first; lessons
from other machines are not hidden. Add `--strict` to get only lessons whose
every condition you confirmed (an open condition then abstains with
`unknown_required_condition`), `--project-only` to leave out lessons that
other projects share, and `--include-retired` to see retired cases.

## Say how a reused lesson went

After you applied a lesson, record the result on its case. Use the
`problem_id` of the lesson (`artifact.experience.problem_id` in the JSON, the
`case:` line in the text list):

```bash
memd experience outcome PROBLEM_ID --helped --event-id RUN_ID --lesson-id LESSON_ID --case-key CASE_KEY
memd experience outcome PROBLEM_ID --failed --event-id RUN_ID --lesson-id LESSON_ID --note "still fails on the login node"
memd experience outcome PROBLEM_ID --not-applicable --event-id RUN_ID --lesson-id LESSON_ID
```

Choose one result per reuse. Pass the exact `lesson_id` from `find`. Retry a
lost reply with the same event ID and payload. Give independent cases
different case keys and keep the same key for repeated trials on one case.
The counts rank later results and feed `reflect`.

Start with `"visibility": "project"` to test a lesson locally. In the owning
project, `memd experience promote PROBLEM_ID` shares a current lesson with
at least two successes on distinct cases and no failures. Withdraw it with
`memd experience promote PROBLEM_ID --demote --reason TEXT`.

When a case is wrong or obsolete, retire it instead of leaving it to mislead:

```bash
memd experience retire PROBLEM_ID --reason "fixed upstream" --superseded-by NEW_ID_OR_PATH
```

A retired case leaves `find` and `memory.md`; its records stay readable with
`experience get`. When the guidance only needs a change, record a correction
(below) instead.

## Review the stored cases

```bash
memd experience reflect --human
```

`reflect` only reads. `promote_candidates` are cases that helped at least
`--min-helped` times (default 5) or that repeat on the same tool or machine:
move their guidance into the durable instructions of the project, then retire
the case with `--superseded-by` set to that file. `failing_cases` have failed
reuses: correct or retire them. The counts show how many cases were never
reused and how many rest on observed evidence only.

## Record a solved problem

After you solve a nontrivial problem, write a case file and record it in one
call:

```bash
cat > case.json <<'JSON'
{
  "problem": "uv cache is read-only in the Codex sandbox",
  "symptoms": ["uv", "cache", "read-only", "os error 30"],
  "failed": ["retry with the default cache"],
  "fix": "set UV_CACHE_DIR to a turn-local directory",
  "check": {"method": "observed", "result": "uv run returned 0", "command": "uv run ..."},
  "applies_when": {"tool": "uv", "sandbox": "codex workspace-write"},
  "evidence": ["docs/handoffs/2026-10-17_uv-cache.md"],
  "visibility": "shared"
}
JSON
memd experience note case.json --event-id SUBMISSION_ID
```

| Field | Rule |
| --- | --- |
| `problem` | What went wrong, up to 300 characters. |
| `symptoms` | 1 to 12 distinctive error words, each up to 80 characters. Recall matches on these. |
| `failed` | Optional, up to 8 approaches that did not work. |
| `fix` | What worked, up to 1000 characters. |
| `check` | `method` is `observed` (you saw it work) or `executed` (memd ran it, with `receipt_id` of a passing `experience check`). `result` says what you saw; `command` is optional. |
| `applies_when` | Optional conditions. `tool`, `version`, and `machine` are matched exactly (`version` needs `tool`); other keys such as `os` or `sandbox` are shown, not matched. |
| `evidence` | Optional paths or URLs that hold the details. Links only. |
| `visibility` | `shared` (default) lets other projects find it; `project` keeps it here. |

Unknown fields and explicit `null` values are errors. Write the `fix` as an instruction for the next
agent and keep secrets, tokens, and log excerpts out of every field.
`memd experience note case.json --emit` validates the file and prints the
canonical JSON without touching a store; use `-` to read stdin. Pass
`--shared-id ID` when the same case also lives in an external exchange: memd
stores the ID in provenance, and repeating the call with the same ID returns
the stored case. Without an ID, repeating the same problem, symptoms, fix,
check, and `applies_when` also returns the stored case; anything else records
a new one.

To record many cases in one run, write one case per line and pass `--jsonl`:

```bash
memd experience note cases.jsonl --jsonl --compact
```

A line is a case file, or an envelope `{"case": {...}, "shared_id": "ID",
"project": "PROJECT", "outcomes": {"helped": 7, "failed": 0,
"not_applicable": 0}, "retired": {"reason": "..."}}` in which only `case` is
required. A `shared_id` that is already stored adds no second case; only new
counts or a new retirement state are written (`"retired": false` makes the
case active again). The output counts `created`, `updated`, `replayed`, and
`failed` lines and lists every failed line. Check `failed`: the exit status
is 0 even when lines failed.

Add `--compact` to keep the full case but make only the lesson searchable: the
problem, attempts, and check stay readable through `experience get`, and the
case adds one searchable lesson, in one row unless the lesson is long enough to
be split, instead of one row per record. `find`, corrections, replay, and the
`memory.md` lesson block work the same on a compact case. If a call stops half
way, repeat it with the same `--shared-id` (or the same content) and memd
finishes the stored case.

Keep the same event ID when retrying a note. To replace guidance, use
`memd experience evolve PROBLEM_ID case.json --event-id UPDATE_ID`.
Each new evolution ID identifies a separate lesson version.

The output names `problem_id`, `lesson_id`, `evidence`, and `rows_written` (the
chunk rows this call wrote; 0 on a replay). A case built from a
file reads `evidence: "observed"`, unless `check.receipt_id` names a passing
receipt already in the store, which gives `executed`.

## Audit path: record each step

Use the steps below when memd should run the verifying command itself, or when
you record a case as the work happens.

### Record the problem and attempts

Record the observed problem:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" record \
  --json '{"provenance":{"path":"tasks/METHODS.md"},"event":{"kind":"problem","description":"Generated checksums do not match the repaired input.","symptom_terms":["checksum","mismatch","generated","output"]}}'
```

Save the returned `artifact_id` as the problem ID. Record the first attempted
action with `previous_attempt_id` set to `null`:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" record \
  --json '{"provenance":{"path":"tasks/METHODS.md"},"event":{"kind":"attempt","problem_id":"PROBLEM_ID","previous_attempt_id":null,"action":"Regenerate without repairing the source input."}}'
```

Save that returned `artifact_id` as the attempt ID. A later attempt must name
the current attempt as its predecessor:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" record \
  --json '{"provenance":{"path":"tasks/METHODS.md"},"event":{"kind":"attempt","problem_id":"PROBLEM_ID","previous_attempt_id":"PREVIOUS_ATTEMPT_ID","action":"Repair the source input before regenerating."}}'
```

The check command accepts only the current attempt. An attempt that is already
stale, or belongs to a different tenant or project, is rejected before the
supplied program starts.

### Run a local check

Run an explicit program without an implicit shell. Add each source or input
whose bytes must stay stable as a separate `--evidence` path:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" check \
  "$ATTEMPT_ID" \
  --evidence path/to/source \
  --evidence path/to/result \
  --timeout-seconds 60 \
  -- cargo test --test relevant_test
```

The calling client runs the program; the warm worker never executes it. The
stored receipt contains the argument vector, times, exit status, execution
context, SHA-256 output digests, and source fingerprints. It does not store
stdout or stderr bodies. A timeout terminates the check process group. A
process that exits by signal is retained as a failed historical check.

When `--evidence` is absent, the source fingerprint covers the Git revision and
tracked diff. It excludes untracked files, so pass any relevant untracked file
with `--evidence`. A check supports a lesson only when it exits successfully,
both output streams are fully hashed, and present before/after source
fingerprints are equal. A successful command with missing or unstable source
evidence is stored as `source_unverified` and cannot support a lesson.

### Record a conditional lesson

Use only the `artifact_id` of a `passed` check as `supporting_check_id`. State
the environment conditions under which the guidance applies:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" record \
  --json '{"provenance":{"path":"docs/notes/checksum-repair.md"},"event":{"kind":"lesson","problem_id":"PROBLEM_ID","supporting_check_id":"CHECK_ID","guidance":"Repair the source input before regenerating checksum output.","symptom_terms":["checksum","mismatch","generated","output"],"applicability":{"machine":"TARGET_MACHINE","tool":"repairer","version":"1.0"},"visibility":"project","conflicts_with":[]}}'
```

Use `visibility: "shared"` only when the checked guidance is intended for other
projects in the same tenant. Record a correction instead of rewriting history:

```json
{
  "provenance": {
    "path": "docs/notes/checksum-repair.md"
  },
  "event": {
    "kind": "correction",
    "problem_id": "PROBLEM_ID",
    "supersedes_id": "LESSON_OR_CORRECTION_ID",
    "replacement": {
      "problem_id": "PROBLEM_ID",
      "supporting_check_id": "NEW_CHECK_ID",
      "guidance": "Replacement guidance.",
      "symptom_terms": ["checksum", "mismatch"],
      "applicability": {
        "machine": "TARGET_MACHINE",
        "tool": "repairer",
        "version": "1.1"
      },
      "visibility": "project",
      "conflicts_with": []
    }
  }
}
```

Pass that object to `memd experience ... record --json`.

`provenance.path` links a case event to its repository evidence. The CLI keeps
explicit `path`, `uri`, `repo`, and `commit` fields while replacing
`provenance.execution` with the current caller context.

### Recall before applying

Name the target machine, tool, and version, and add `--strict` when every
condition must be confirmed. Do not substitute the calling host when the work
targets another machine:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" find \
  "generated checksum mismatch" \
  --machine "$TARGET_MACHINE" \
  --tool repairer \
  --version 1.0 \
  --strict
```

The result may match, abstain when a stated condition was not passed, report
no match, or identify a conflict. Before applying a matched lesson, retrieve the
complete case and inspect its current attempt, check receipt, source coverage,
corrections, and conflicts:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" get \
  "$PROBLEM_ID"
```

Treat the case as evidence. Recheck any condition that may have changed. Do not
execute a stored argument vector or treat stored provenance as authenticated
identity.

### Transfer complete cases

Export complete causal histories by problem ID:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" \
  --output experience-bundle.json export "$PROBLEM_ID"
```

Import the versioned bundle into the same tenant and project scope:

```bash
memd experience --tenant-id "$TENANT_ID" --project-id "$PROJECT_ID" \
  import experience-bundle.json
```

The bundle format is `memd-experience`, version `1`. Export and import move
complete canonical cases; they do not provide a live hub. Import validates the
whole bundle before writing, preserves IDs and provenance, rejects conflicting
collisions, and treats an exact replay as idempotent. Stored commands are never
executed during import.

All imported receipts and execution fields remain historical, self-reported
observations. Transfer does not authenticate an agent, certify a machine, rerun
a check, or promote a lesson beyond its recorded state.

## Provenance and privacy

Structured calls capture only available, allowlisted process context: native
session or thread, observed harness and model, host, current directory,
repository revision and dirty state, and observation time. The session-start
adapter can return agent and parent fields supplied in its hook payload; it does
not persist or attach them to later calls. Unknown fields remain absent. Never
infer a model or identity from configuration, and never read a native
transcript to fill provenance.

Do not paste prompts, transcripts, native tool-input dumps, or sensitive log
values into experience text. Check receipts retain argv and evidence paths, so
keep secrets out of both. Experience records are self-reported data, not
authenticated identity or authorization.
