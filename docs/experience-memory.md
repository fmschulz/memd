# Experience memory

An experience case connects a problem to attempted repairs and their check
results. A supported lesson states where the repair applies. Cases use
memd's canonical task-artifact store and give later sessions a concise account
to inspect. Repository files hold source code, full logs, plans, and handoffs.

The experience commands require memd 1.8.0 or later. `experience note` needs
memd 1.9.0 or later. See the [worked procedure](experience-how-to.md)
and [CLI reference](cli-reference.md#experience).

There are two ways to record a case. `experience note FILE` turns one case file
into the whole record in a single call, and is the normal way for an agent
that has solved a problem. The step-by-step commands (`record`, `check`) are
the audit path: they let memd run the verifying command itself.

## A case preserves the reasoning trail

<figure class="memd-figure">
--8<-- "docs/figures/experience-case.svg"
<figcaption>One case: a problem, the attempts with their checks, the lesson that a passing check supports, and a later correction.</figcaption>
</figure>

Each attempt names its problem and preceding attempt. A check names the exact
attempt it tested. A lesson names a supporting check and states its symptom
terms, machine, tool, and version constraints. A correction supersedes a
lesson without deleting the earlier record. Competing corrections remain
visible as a conflict; recall does not choose between applicable conflicting
lessons.

`experience get` preserves failed checks in history. The general `task.resume`
view takes current blockers and follow-ups from the latest task-state snapshot,
using observation time when available. An old failure remains inspectable
without becoming a current blocker again.

## A case file records a solved problem in one call

`experience note case.json` reads a JSON case file (or `-` for stdin) and stores
a problem, one attempt for each failed approach and one for the fix, a check
on the fix, and a lesson. The same file is the exchange format for tools that
carry cases between machines.

```json
{
  "problem": "uv cache is read-only in the Codex sandbox",
  "symptoms": ["uv", "cache", "read-only", "os error 30"],
  "failed": ["retry with the default cache"],
  "fix": "set UV_CACHE_DIR to a turn-local directory",
  "check": {"method": "observed", "result": "uv run returned 0", "command": "uv run ..."},
  "applies_when": {"tool": "uv", "sandbox": "codex workspace-write"},
  "evidence": ["docs/handoffs/2026-10-17_x.md"],
  "visibility": "shared"
}
```

| Field | Rule |
| --- | --- |
| `problem` | Required, 1 to 300 characters. |
| `symptoms` | Required, 1 to 12 distinctive words or phrases, each up to 80 characters. They drive recall. |
| `failed` | Optional, up to 8 approaches that did not work, each up to 300 characters. |
| `fix` | Required, up to 1000 characters. It becomes the lesson guidance. |
| `check` | Required. `method` is `observed` or `executed`; `result` is up to 300 characters; `command` is optional; `receipt_id` is optional and only valid with `executed`. |
| `applies_when` | Optional, up to 8 keys (`^[a-z][a-z0-9_]{0,31}$`) with values up to 80 characters. `tool`, `version`, and `machine` become exact recall conditions, and `version` needs `tool`. Other keys (`os`, `sandbox`, `harness`, ...) are stored on the lesson as `context`; recall shows them and does not filter on them. |
| `evidence` | Optional, up to 8 paths or URLs, each up to 300 characters. They are stored as `links` and never copied. |
| `visibility` | `shared` (default) or `project`. |

The file is strict: an unknown field is an error, an explicit `null` for an
optional field (`check.command`, `check.receipt_id`, `failed`, `applies_when`,
`evidence`, `visibility`) is an error, and the body may not exceed 32 KiB. `--emit` validates the file and prints the canonical JSON without
opening a store, so it needs no tenant, project, or writable directory.
`--shared-id ID` stores `agentdash:ID` in the provenance of every record it
writes. Without `--event-id`, memd looks for the same shared ID in this
project. If you omit both IDs, it compares the problem, symptoms, fix,
check and `applies_when` in this project. It ignores `failed`, `evidence`
and `visibility` in this comparison. A replay returns the
stored case (`"replay": true`) and writes nothing. The output names
`problem_id`, `attempt_ids`, `check_id`, `lesson_id`, `evidence`, and
`rows_written`, the number of chunk rows the store wrote for the call.

`--compact` stores every record of the case as above but makes only the lesson
searchable: one searchable lesson, in one row unless the lesson is long enough
to be split into several. Without it, each record (problem, each attempt,
check, lesson) is searchable and gets its own row.

A call that stops half way leaves an unfinished case: a problem, perhaps
attempts and a check, but no lesson. The same submission finishes it. Memd
looks the case up in the artifact tables, not through a row, because a compact
case has no row before its lesson. The stored problem, symptoms, attempts and
check must be the start of the file's, and they must carry the same
`agentdash:ID` as the call, or none when the call has no `--shared-id`. Memd reuses them, writes the missing records, and returns
`"replay": false` with the rows of that call only. If the stored records differ
from the file, as when another case reuses the ID, memd leaves them alone and
adds a new case, as before. `experience get`, replay, corrections, `experience find`,
the `memory.md` lesson block, and the session-start content rule read lessons
and the artifact tables, so they work the same on a compact case. A case first
stored in full and sent again with `--compact` is a replay. `experience export`
and `experience import` still regenerate one row per record on the importing
store. `--compact` with `--emit` validates and prints only.

### Observed and executed evidence

memd does not run the command in a case file, so a check there is the agent's
report. The lesson is labelled by how its check was established:

- `evidence: "executed"`: a check receipt that `experience check` produced by
  running the command, as described below.
- `evidence: "observed"`: an agent-reported check (`observed_check` in `get`
  output, with status `observed`). It stores the result and optional command.
  It has no exit code, no output hashes, and no source fingerprint, so it
  never counts as a verified success.

A case with `method: "executed"` and a `receipt_id` must name a passing receipt
that is already in this store. The lesson is added to that receipt's problem
and reads `executed`; the file's `failed` list is not recorded again, because
that problem already has its attempts. Other guidance, another receipt, or
another shared ID adds a further lesson to that problem. A case with
`method: "executed"` and no receipt is only the agent's word, so it is stored
as observed.

`find` and `get` show the label on each lesson (`evidence`). Treat an
observed lesson as a lead to recheck.

## Provenance belongs to the caller

Before dispatching to a warm worker, the CLI captures the calling directory,
host, Git revision and dirty state, and available native session, thread,
harness, and reported model fields. Missing values stay absent. It does
not infer a model from a default configuration or read a transcript to discover
identity. Native session IDs remain distinct from semantic task IDs.

The optional native session-start adapter can also return agent and parent IDs
from its hook payload. Those fields are not automatically bound to later CLI
writes. Pass a repository evidence link in `provenance.path`, `uri`, `repo`,
or `commit`; CLI enrichment preserves these fields while setting
`provenance.execution` from the current caller.

Search episodes carry the requesting thread even when several sessions share
one warm worker. Structured writes carry execution context in
`provenance.execution`. Check receipts also carry their execution context and,
where available, a digest of the tracked Git diff. Environment values and hook
payloads report identity; they do not authenticate it.

## What a check proves

`experience check` runs the explicitly supplied program in the requesting
CLI process. The worker stores the receipt. The receipt includes argv, working
directory, start and finish times, exit code, timeout status, output hashes,
and source fingerprints. Standard output and standard error are hashed as
streams; their text is not stored. Arguments and paths are stored, so secrets
must not appear in them.

A receipt supports a lesson only when the command exits successfully, both
output hashes are complete, and the before/after source fingerprints are
present and equal. Without explicit evidence paths, the fingerprint covers
the Git revision and tracked diff. Untracked files require `--evidence`;
explicit evidence covers only the named files. A successful command with
unknown or changed source receives `source_unverified` status.
Matching snapshots do not detect a change that was made and reverted between
them.

The receipt establishes the recorded process result and stability of the
covered source. Whether the check was sufficient, and whether its result
supports the guidance, still requires judgment. The lower-level
`experience.record_check` operation
accepts caller-reported historical receipts. Imports preserve those reports
without rerunning checks. Experience artifacts remain `Canonical`, and never
gain `VerifiedRecord` trust merely because a receipt says `passed`.

The command deadline includes process completion and output collection.
On Unix, timeout and handled interruption terminate the verifier's process
group. A descendant that deliberately leaves that group, or a client killed
with `SIGKILL`, is outside that cleanup guarantee. This executor is not a
sandbox.

## Recall checks applicability before returning guidance

`experience find` searches current lessons in the requested tenant. A lesson
matches the query by shared words or by calibrated semantic similarity:

- **Lexical overlap:** after common words are removed, each query word found in
  the lesson's symptom terms counts 2 and each one found in its guidance counts
  1. The sum is `lexical_score`.
- **Calibrated semantic similarity:** lesson projections embed the problem
  statement, symptom terms, applicability tags, and guidance. When the store has
  a dense embedding index, `experience find` queries raw un-normalized cosine
  similarity directly (avoiding hybrid reranker normalization where unrelated
  queries score near 1.0) and admits zero-lexical-overlap paraphrases at
  `semantic_score >= 0.45` while abstaining on unrelated queries. On stores
  without embeddings (`--in-memory` or `text_fallback`), exact substring matches
  (score 1.0) admit a lesson at `>= 0.5`; `bm25-only` scores rank lexical
  matches without admitting zero-overlap rows.

Write the distinctive words of an error into `symptoms` when you record a case;
lexical overlap and dense embeddings reinforce each other.

Machine, tool, and version conditions use exact string equality. A lesson that
states another value than the one you pass is left out. A condition that the
lesson states and you do not pass does not block the lesson: it is named in
`unverified_conditions`, and you decide whether the lesson fits. With
`--strict`, such a lesson makes recall abstain with
`unknown_required_condition`, as every release up to 1.10.1 did. Lesson
conditions that are not stated impose no restriction.

The CLI does not filter by the calling machine. It passes the host name as a
preference: a lesson recorded for that machine has its `machine` condition
confirmed, and a lesson for another machine stays in the result with `machine`
unverified. So a lesson that was recorded on one machine and copied to another
is still found. With `--strict`, the calling machine stands in for `--machine`
and filters again. An explicit `--machine` always filters.

Matches are ordered by: tool and version confirmed before unverified; then the
sum of `lexical_score` and `semantic_score` (the word score decides, and the
search score separates lessons with close word scores); then lessons of the calling
machine; then `helped - 2 * failed` of the case; then the newest lesson.
Retired cases are left out unless you pass `--include-retired`. `--human`
prints the same result as a short text list.

Lessons from the requested project always qualify. Lessons from another
project qualify when the lesson has `visibility: "shared"`; pass
`--project-only` to leave them out. Tenant boundaries still apply.
`experience get` reads a case from another project when the case has a current
shared lesson; any other case needs its own project. The other project sees
only the shared lessons and corrections and the checks that support them. It
also gets the problem, every attempt, and the other checks with their
receipts, so share only guidance that suits that.
Recall returns `matches`, or `abstain` with `no_match`,
`unknown_required_condition` (only with `--strict`), or `conflict`. Conflicting
current lessons abstain in both modes. Recall does not run stored commands.
Ordinary hybrid `search` can still return projected case text as a candidate;
use `experience find` when applicability and correction handling are required.

## Outcomes, retirement, and reflection

After you reuse a case, say how it went:

```bash
memd experience outcome PROBLEM_ID --helped          # or --failed, --not-applicable
memd experience retire PROBLEM_ID --reason "fixed upstream" --superseded-by REF
memd experience reflect --human
```

Use `--event-id ID` on a single `note`, `evolve`, or `outcome` write. Reuse
the ID if the reply is lost. IDs accept 1 to 128 ASCII letters, digits,
periods, underscores, colons or hyphens. A note ID identifies an active
case in the tenant and project. Evolution and outcome IDs each apply to
one problem. A retry returns the original lesson ID and `replayed: true`.

For `note` and `evolve`, retry with the same case and `--shared-id`.
A match returns `replay: true` and `rows_written: 0`, even after a later
correction. If you omit `visibility` on an evolution, the retry uses the
scope of that evolution. You can change `--compact` on a retry.
A different payload fails with `conflicting event_id replay` and writes
nothing. If only retired notes have that ID, the same check applies.
Repeating an identical note after retirement creates a new active case
unless the note cites a receipt. A receipt stays with its problem, so
the retry returns the stored lesson. A new evolution ID creates a new
version even if its text matches the current lesson.

Pass the `lesson_id` from `find` as `--lesson-id` to report on that version
even after a correction. Omit it to bind to the sole current lesson, if
there is one. A retry must match the outcome, case key, note and any
explicit lesson ID. Store a counterexample with `--failed --note TEXT`.
The note remains in the outcome event in `get`. After demotion, the
reporting project can still retry its own keyed outcome and recover the
counts at the time of the write. It cannot read later private outcomes.

Use a stable `--case-key KEY` for each independent problem where the lesson
was tried. Repeated successes on one key count once toward
`distinct_helped_cases` in `reflect` and `promote`. Blank or missing case
keys and synced totals supply no distinct keys.

```bash
memd experience outcome PROBLEM_ID --helped --lesson-id LESSON_ID --event-id run:1 --case-key task-a
memd experience outcome PROBLEM_ID --helped --lesson-id LESSON_ID --event-id run:2 --case-key task-b
memd experience promote PROBLEM_ID --reason "Worked on both tasks"
memd experience promote PROBLEM_ID --demote --reason "Failed on read-only mounts"
```

Start with `"visibility": "project"` in the case file to keep a lesson
private during evaluation. Only the owning project can change visibility.
Promotion requires one current lesson on an active case, zero failures on
that version and at least two successes across at least two distinct cases.
Set positive thresholds with `--min-helped` and `--min-distinct-cases`.
Demotion requires a reason. Both changes preserve the lesson ID, counts
and history. Reflection suggests cases for review and never changes visibility.

`outcome` appends one event per reuse. `retire` appends one too, and from
then on `find`, `Recent Lessons`, and `Host Gotchas` leave the case out. Both
work on a case of another project when it has a shared lesson, the same rule
as `get`. Nothing is rewritten or deleted: `get` shows every event, and
`find --include-retired` still returns a retired lesson with its reason.

A case has two sources of counts. Each `outcome` event in this store counts
once. An external exchange can also report counts for the whole fleet through
a batch envelope (below); the newest such report is the baseline. The
`outcomes` of a case are the local events plus the baseline. Report a reuse in
one place only, or it counts twice. The newest retire or unretire event, in
the order the store created them, decides whether the case is retired.

These events are stored with the case and never get a searchable row, so they
cannot appear in `memd search` results. A memd release up to 1.10.1 cannot
read a case that holds one, so upgrade every memd that opens the same store.

`reflect` reads the cases of the project and the cases other projects share
(`--project-only` leaves those out) and writes nothing. A case counts when it
has a current lesson.

| Field | Meaning |
| --- | --- |
| `promote_candidates` | Active cases with `helped` of at least `--min-helped` (default 5), or in a cluster of two or more. Ordered by `helped - 2 * failed`, then cluster size, then newest. These are worth moving into durable project guidance. |
| `failing_cases` | Active cases with at least one `failed` reuse, most failures first. Correct or retire them. |
| `active_count`, `retired_count` | Cases that are not retired, and retired cases. |
| `executed_count`, `unverified_observed_count` | Active cases by the evidence of their lesson. |
| `zero_reuse_count` | Active cases without any outcome. |

Two cases are in one cluster when they state the same tool and machine (at
least one of the two) and share at least half of the symptom words of the
shorter list. Each list entry names its `cluster_size` and
`similar_problem_ids`.

## Batch ingest

`experience note FILE --jsonl` stores many cases in one run, so a sync of many
cases starts one process instead of one for each case. Each line is a case
file, or an envelope that adds what an exchange knows about the case:

```json
{"case": {"problem": "...", "symptoms": ["..."], "fix": "...", "check": {"method": "observed", "result": "..."}},
 "shared_id": "EXP-17", "project": "pipelines",
 "outcomes": {"helped": 7, "failed": 0, "not_applicable": 0},
 "retired": {"reason": "fixed upstream", "superseded_by": "EXP-21"}}
```

(One envelope is one line; it is wrapped here to fit the page.) Only `case` is
required. `project` records the case in that project instead of the project
of the call. `outcomes` replaces the baseline of the case. `retired` takes an
object to retire the case, `false` to make it active again, and `null` or no
field to leave it as it is.

A line whose `shared_id` the tenant already stores, in any project, never adds
a second case, and the stored text is not compared. Only a changed baseline or
retirement state is written. A line without a `shared_id` follows the replay
rule of a single `note`. The summary counts `processed`, `created`, `updated`
(a stored case got a new baseline or state), `replayed` (nothing changed) and
`failed` lines, and lists each failed line with its number and error. A failed
line does not stop the run and the exit status stays 0. Add `--compact` to
write one searchable row for each new case.

## Reuse and success are separate observations

The counts above are reports by the agent that reused a case. They rank
lessons within `find` and `Host Gotchas`; they do not feed the retrieval
ranking of `memd search`.


The passive Codex outcome scanner records `observed_used` when it recognizes a
retrieved item in a later tool action. That observation carries no success
credit and does not improve retrieval ranking. It uses the action's recorded
time and avoids counting the same action again when a transcript grows.
Recognizable legacy scanner acceptances remain in history but are excluded
from outcome priors.

An explicit task outcome can still name the memories that affected a verified
result. The quality of that attribution depends on the caller's evidence.
Retrieval counts, reuse counts, and successful checks answer different
questions; none alone establishes that memory improved an agent's work.

## Case transfer

A case file (above) is also the unit for an external exchange, such as a shared
service that stores cases for many machines. The service holds its own copy;
`experience note FILE --shared-id ID` keeps a local memd copy that carries the
service's ID in its provenance. memd has no code for any particular service.

The versioned `memd-experience` bundle preserves canonical artifact IDs,
timestamps, provenance, attempts, checks, lessons, and corrections. Import
validates the causal history, scope, envelope, and collisions before writing.
An exact replay inserts nothing. Search projections are regenerated and may
have different chunk IDs. Outcome, retirement and visibility events travel in
the bundle without search rows. Upgrade all readers before writing visibility
events. Older readers cannot decode the new event kind. The bundle excludes
retrieval episodes and task outcomes from `memd outcome`. OMF remains the
separate interchange for raw memory chunks.

Import does not retarget tenants or projects, execute argv, authenticate the
origin, or promote trust. A storage failure during a multi-artifact import may
leave a partial import; replaying the same bundle resumes it. Keep a local
store on each machine and transfer bundles explicitly. Continuous replication
and automatic merge of divergent histories are not implemented.

The [validation notebook](https://github.com/fmschulz/memd/blob/main/evals/bench/experience-memory/validation.ipynb)
records execution of deterministic cases, real CLI commands, and transfer
between two stores on one machine. Those checks establish the tested
behaviors, not an improvement in open-ended agent accuracy or latency.
