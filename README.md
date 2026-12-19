# memd

[![Version](https://img.shields.io/badge/version-1.10.1-blue)](CHANGELOG.md)
[![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust&logoColor=white)](Cargo.toml)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![Docs](https://img.shields.io/badge/docs-fmschulz.github.io%2Fmemd-blue)](https://fmschulz.github.io/memd/)

`memd` is a local memory CLI for coding agents and AI scientists. Each trusted
machine gets one shared, persistent store: raw searchable content, structured
task history, and canonical collaboration artifacts. A hybrid dense + sparse
stack indexes it. Experience cases connect problems, attempts, check receipts,
and conditional lessons, with the calling session's provenance.

Agents retrieve bounded context with `memd agent-context` or `memd search`,
read the generated context file, and record operational facts with `memd add`.
Keep project plans, test results, and handoffs in repository files. Use memory
for facts those files cannot answer, such as another machine's mounts,
scheduler constraints, or deployment state. A larger model context still needs
those facts to be supplied. Record a concise case when a checked repair could
help another session, and link to repository evidence. Whether memd saves work should be measured
through verified task outcomes.

For low-latency local use, `memd` keeps the store and indexes hot through a
private CLI-managed warm worker driven by ordinary CLI commands.

A new store embeds with `bge-small` (BAAI/bge-small-en-v1.5, 384 dimensions).
The first embedding downloads the 133 MB model. An existing store keeps the
model it records (`all-minilm`, `bge-small` or `bge-base`) with no flag, no
rebuild and no download. `--embedding-model` is optional. Name a model only to
switch a store, which takes `MEMD_BACKFILL_HNSW_ON_STARTUP=1` on a writer and
rebuilds dense vectors from segments. See
[Embedding models](docs/configuration.md#embedding-models) for the exact
steps. Both BGE models use CLS pooling, unit-normalised vectors, and a
query-only instruction prefix.

**Full documentation: [fmschulz.github.io/memd](https://fmschulz.github.io/memd/)**

## What it does

| Surface | Purpose | Primary CLI commands |
| --- | --- | --- |
| Raw memory | Store operational facts and index selected source material for retrieval | `memd add`, `memd search`, `memd get`, `memd stats` |
| Experience cases | Connect problems, attempts, check receipts, lessons, and corrections; recall lessons by error words, ranked with hybrid search, with their open conditions named; count reuse, retire, and review cases | `memd experience note`, `find`, `get`, `check`, `outcome`, `retire`, `reflect`, `export`, `import` |
| Agent context | Bounded pre-work context + JSON audit logs | `memd agent-context --output .memd/context.md` |
| Startup memory | Refresh project `memory.md` with scope, health warnings, and ranked facts filtered against repository documents | `memd memory-md`, `memd eval-memory-md` |
| Usefulness report | Usage-ledger and store self-diagnosis for growth, learning, retrieval, and warnings | `memd report --strict` |
| Warm CLI | Keep store/index state hot for repeated local calls | `memd warm start`, `memd warm status` |
| Batch CLI | Many structured operations in one loaded process | `memd batch --jsonl requests.jsonl` |
| Export/import | Transfer raw chunks through OMF or complete canonical experience cases through versioned bundles | `memd export-omf`, `memd import-omf`, `memd experience export`, `import` |
| Operations | Structured memory/task/artifact/context/code/debug ops | `memd call task.start --json '{...}'` |
| Guardrails | Pin tenant/project scope and verify CLI-first agent wiring | `memd init`, `memd doctor` |

By default, `memd search` and `memd agent-context` rank task summaries
alongside other project results. To favor digests and canonical summaries,
pass `--mode` with `brief_project`, `resume_task`, `find_failures`,
`find_decisions`, `find_evidence` or `find_highlights`.
Use `--compact` and `--token-budget` to keep agent context small.
Use memd 1.8.0 or later for experience commands.
`memd experience find "error words"` needs no other flag: it names the
conditions it could not confirm instead of withholding the lesson.
Follow [Record a checked repair](https://fmschulz.github.io/memd/experience-how-to/)
for a runnable failure, repair, recall, and transfer example. The
[experience model](https://fmschulz.github.io/memd/experience-memory/) explains
source coverage, abstention, and the limits of caller-reported provenance.

The warm worker keeps an in-memory index of current lessons. Each search
checks scope, conditions and conflicts and ranks the matches for that query.
The next search sees new outcomes, corrections and retirements. A fresh
process reads the same event history without writing a lesson index to disk.
Workers default to one Rayon thread per embedding pass. They can still run
several passes at once. An explicit `RAYON_NUM_THREADS` takes precedence.
The `experience find` client starts two Tokio worker threads unless you
set `TOKIO_WORKER_THREADS`.

High-priority durable writes (`priority:8+` or `importance:8+`) must include
a concrete `Agent action:` line. The gate accepts a sentence of at least 24
characters containing an imperative verb (verify, run, use, check, avoid,
prefer, record, treat, ...). A write missing that action is admitted at
priority 7 with a warning. Tell the next agent what to verify, run, reuse, or avoid.

## 30-second quickstart

```bash
git clone --depth 1 https://github.com/fmschulz/memd
cd memd
make install   # prebuilt binary (seconds; compiles only if needed) + skill + enforcement
memd doctor
```

Prebuilt binary only (no clone):

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/fmschulz/memd/releases/latest/download/memd-installer.sh | sh
```

From source, manual:

```bash
cargo build --release
```

First memory:

```bash
memd add \
  --tenant-id quickstart --project-id auth \
  --chunk-type summary --tags kind:note \
  --text "parseConfig reads TOML and validates required auth fields"

memd search \
  --tenant-id quickstart --project-id auth \
  --query "auth config validation" --compact --token-budget 2000

memd agent-context \
  --tenant-id quickstart --project-id auth \
  --query "auth config validation prior work" \
  --k 2 --token-budget 700 --output .memd/context.md
```

Full walkthrough: [Quick start](https://fmschulz.github.io/memd/quickstart/).

## Architecture

![memd layers: callers, the CLI, retrieval and the store, and the files on disk](docs/figures/architecture-layers.svg)

More: [Architecture](https://fmschulz.github.io/memd/architecture/),
[Trust boundary](https://fmschulz.github.io/memd/trust-boundary/),
[Data layout](https://fmschulz.github.io/memd/data-layout/).

## Concurrency model

Writes route through the private warm worker by default (`--warm auto` starts
or reuses it for routable commands), and the worker holds the data-dir
exclusive writer flock for its lifetime; any direct-write fallback or
`--warm off` write takes the same flock with a bounded retry. Reads open the
store in ReadOnly mode without taking the lock or mutating disk, and the worker
probes SQLite `data_version` before each request so direct fallback mutations
are visible before serving. More: [Shared topology](https://fmschulz.github.io/memd/shared-topology/)
and [Operational contract](https://fmschulz.github.io/memd/operational-contract/).

## Benchmark

Retrieval lane comparison on upstream
[`locomo10.json`](https://github.com/snap-stanford/locomo), 10 conversations,
5,882 turns, 1,531 evaluated questions, measured on the released v1.5.0 binary:

| Lane | MRR@10 | Hit@10 | Mean search |
|---|---:|---:|---:|
| hybrid (default) | 0.4762 | 0.6845 | 36.91 ms |
| BM25 only | 0.3375 | 0.5467 | 14.16 ms |
| dense only | 0.3228 | 0.5669 | 32.93 ms |

Hybrid retrieval buys 0.139 MRR@10 over BM25 for roughly 2.6x the search
latency. On code retrieval the ordering is different: dense, adaptive, and
hybrid lanes tie on answer accuracy (73.0%, 72.8%, 72.5%) and each beats BM25
(65.0%). Pick the lane against your own corpus rather than assuming the
default.

Default model and speed in 1.10.0. New stores embed with `bge-small`. In the
2026-11-18 retrieval benchmark (hybrid lane, single runs, turn Recall@10 /
nDCG@10), `bge-small` scored 64.1 / 49.4 on LoCoMo against 56.8 / 41.8 for
`all-minilm`, at about twice the ingest cost. On a 19,025-chunk store,
1.10.0 against 1.9.0 on the same machine and workload, both with `all-minilm`
(median of 5 runs):

| Measure | 1.9.0 | 1.10.0 |
|---|---:|---:|
| Ingest per chunk | 134.6 ms | 12.9 ms |
| `session-start`, project with 9,500 facts | 5,297 ms | 1,946 ms |
| Cold `get` | 229 ms | 21 ms |
| Warm search, code-like token, 9,500-chunk project | 1,884 ms | 198 ms |
| Cold search, peak memory | 537 MB | 264 MB |

On a store shaped like a real one (10,625 rows, most of them generated
experience rows), `memory.md` showed 9 of 9 curated project facts instead of
0 of 10, and took about 0.5 s instead of 1.4 s.

Cross-system answer-accuracy comparisons against other memory tools are not
published here. They live in the benchmark repository behind immutable phase
manifests and a verified artifact bundle, because a comparison is only
meaningful when the source commit, binary digest, dataset, answer model, and
judge are pinned for every system. See
[Benchmarking](https://fmschulz.github.io/memd/benchmarking/) for the evidence
contract, the internal release gates, and the reproduction commands.

## Agent skill

The agent skill is the default way to make agents use `memd` through the CLI.

`make install` from the [30-second quickstart](#30-second-quickstart) installs
the binary, the agent skill, and the enforcement wiring. It tests the prebuilt
release binary and builds from source only if that fails
(`make install-prebuilt` is a kept alias). The prebuilt installer alone
installs only the binary. `make install-source` always builds from source,
`make install-binary` installs only the binary, `make menu` opens an
interactive TUI to pick components, and `make uninstall` removes what
`make install` installed.

Keep the clone: by default the installed skill is a symlink into it. Run
`make install INSTALL_METHOD=copy` for a standalone copy. Use
`make install-skill-bundle` to copy the current skill plus the
repo-built binary into each unique existing standard skill directory among
`~/.agents/skills`, `~/.claude/skills`, and `~/.codex/skills`.

Run `memd doctor` after installation to verify the binary, data directory,
global rules, SessionStart hook, and current project scope.

More: [Agent skill](https://fmschulz.github.io/memd/agent-skill/),
[Self-improvement loop](https://fmschulz.github.io/memd/self-improvement/).

## Compiled wiki

[`tools/wiki/`](tools/wiki) ships `memd-wiki`, a Python console script that
compiles a Karpathy-style markdown wiki from live `memd` project state
(`index.md`, `log.md`, `projects/<project_id>.md`,
`tasks/<task_id>.md`, `libraries/{failures,decisions,evidence,highlights}.md`).
Pages are trust-aware: they display `trust_tier`, `requires_verification`,
and `grounded_by` links.

```bash
pip install -e tools/wiki/
memd-wiki build
memd-wiki serve
```

More: [Compiled wiki](https://fmschulz.github.io/memd/compiled-wiki/).

## More

- [Quick start](https://fmschulz.github.io/memd/quickstart/)
- [CLI reference](https://fmschulz.github.io/memd/cli-reference/)
- [Configuration](https://fmschulz.github.io/memd/configuration/)
- [OMF — Open Memory Format](https://fmschulz.github.io/memd/omf/)
- [Task-memory schema](https://fmschulz.github.io/memd/scientific-task-memory/schema/)
- [Changelog](CHANGELOG.md)
