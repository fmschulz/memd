"""Compare complete BM25 experience replies and verify candidate ingestion."""

import argparse
import json
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path

BACKGROUND = 3000


@dataclass(frozen=True)
class Probe:
    """Expect the listed fixes in order or a specific abstention reason."""

    query: str
    expected: tuple[str, ...] | str
    options: tuple[str, ...] = ()
    tenant: str = "alpha"


PROBES = (
    Probe("quartz timeout", ("local", "shared")),
    Probe("quartz timeout", ("local",), ("--project-only",)),
    Probe("quartz timeout", ("foreign",), tenant="beta"),
    Probe("glacier", ("updated",)),
    Probe("obsolete", "no_match"),
    Probe("tundra", "conflict"),
    Probe("alpine", "no_match"),
    Probe("alpine", ("retired",), ("--include-retired",)),
    Probe("granite", "unknown_required_condition", ("--strict",)),
    Probe("granite", ("conditional",), ("--strict", "--tool", "cargo")),
)


@dataclass(frozen=True)
class Client:
    """Run each command in a fresh process without inherited user settings."""

    binary: Path
    root: Path

    def call(self, *args: str, tenant: str = "alpha", stdin: str = "") -> dict:
        """Read the CLI reply and leave diagnostics on stderr."""
        process = subprocess.run(
            [
                self.binary,
                "--data-dir",
                self.root / "store",
                "--search-variant",
                "bm25-only",
                "experience",
                "--warm",
                "off",
                "--tenant-id",
                tenant,
                "--project-id",
                "local",
                *args,
            ],
            cwd=self.root,
            env={"HOME": str(self.root)},
            input=stdin,
            stdout=subprocess.PIPE,
            encoding="utf-8",
            check=True,
            timeout=180,
        )
        return json.loads(process.stdout)


def _case(symptom: str, fix: str, *, visibility: str = "project") -> dict:
    return {
        "problem": symptom,
        "symptoms": symptom.split(),
        "fix": fix,
        "check": {"method": "observed", "result": "passed"},
        "visibility": visibility,
    }


def _seed(client: Client) -> None:
    # Distinct projects bound the per-project replay scan during ingestion.
    rows = [
        {"project": f"archive{i}", "case": _case(f"noise{i}", "reset")}
        for i in range(BACKGROUND)
    ]
    rows[:0] = [
        {"case": _case("quartz timeout", "local")},
        {
            "case": _case("quartz", "shared", visibility="shared"),
            "project": "remote",
        },
        {"case": _case("quartz timeout", "hidden"), "project": "remote"},
        {"case": _case("alpine", "retired"), "retired": {"reason": "expired"}},
        {
            "case": {
                **_case("granite", "conditional"),
                "applies_when": {"tool": "cargo"},
            }
        },
    ]
    report = client.call(
        "note", "--jsonl", "--compact", "-", stdin="\n".join(map(json.dumps, rows))
    )
    if report["created"] != len(rows):
        raise SystemExit(f"Incomplete fixture: {report}")
    client.call(
        "note",
        "--compact",
        "-",
        tenant="beta",
        stdin=json.dumps(_case("quartz timeout", "foreign")),
    )
    _revise(client, "obsolete", "glacier", conflict=False)
    _revise(client, "tundra", "tundra", conflict=True)


def _revise(client: Client, old: str, new: str, *, conflict: bool) -> None:
    note = client.call(
        "note", "--compact", "-", stdin=json.dumps(_case(old, "original"))
    )
    lesson = {
        "problem_id": note["problem_id"],
        "supporting_check_id": note["check_id"],
        "guidance": "updated",
        "symptom_terms": [new],
        "visibility": "project",
        "evidence": "observed",
    }
    if conflict:
        event = {"kind": "lesson", **lesson, "conflicts_with": [note["lesson_id"]]}
    else:
        event = {
            "kind": "correction",
            "problem_id": note["problem_id"],
            "supersedes_id": note["lesson_id"],
            "replacement": lesson,
        }
    client.call("record", "--json", json.dumps({"event": event}))


def _check_outcome(probe: Probe, reply: dict, source: str) -> None:
    if reply["status"] == "matches":
        actual = tuple(item["artifact"]["summary"] for item in reply["lessons"])
    elif reply["status"] == "abstain":
        actual = reply["reason"]["reason"]
    else:
        raise SystemExit(f"Unexpected {source} reply for {probe}: {reply}")
    if actual != probe.expected:
        raise SystemExit(f"Wrong {source} outcome for {probe}: {actual}")


def _compare(baseline: Client, candidate: Client, fresh: Client, probe: Probe) -> None:
    args = ("find", probe.query, *probe.options)
    before = baseline.call(*args, tenant=probe.tenant)
    after = candidate.call(*args, tenant=probe.tenant)
    if before != after:
        raise SystemExit(f"Reply changed for {probe}:\n{before}\n{after}")
    _check_outcome(probe, before, "baseline")
    # The independent ingest assigns its own IDs and timestamps.
    _check_outcome(probe, fresh.call(*args, tenant=probe.tenant), "candidate ingest")
    record = {"tenant": probe.tenant, "args": args, "outcome": probe.expected}
    print(json.dumps(record), flush=True)


def main() -> int:
    """Exit at the first fixture, scope, ranking or payload failure."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--baseline", type=Path, required=True, help="Frozen memd executable"
    )
    parser.add_argument(
        "--candidate", type=Path, required=True, help="New memd executable"
    )
    args = parser.parse_args()
    with (
        tempfile.TemporaryDirectory() as root,
        tempfile.TemporaryDirectory() as fresh_root,
    ):
        baseline = Client(args.baseline.resolve(), Path(root))
        candidate = Client(args.candidate.resolve(), Path(root))
        fresh = Client(candidate.binary, Path(fresh_root))
        _seed(baseline)
        _seed(fresh)
        for probe in PROBES:
            _compare(baseline, candidate, fresh, probe)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
