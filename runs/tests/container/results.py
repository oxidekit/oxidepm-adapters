import hashlib
import json
from pathlib import Path
import re
import sys
import time


CONTAINER = "container-tested"
UNENFORCED = "container-tested (sandbox not enforced here)"
UNPROVEN = "not proven"

# Scenario name, Suite method, adapters whose grants the scenario uses.
SCENARIOS = (
    ("enable", "enable", ("runs", "runs-remote", "runs-upgrade", "unreal", "deploy", "ledger", "guard")),
    ("runs-noop-and-exec", "noop_and_exec", ("runs",)),
    ("judge", "judge", ("runs",)),
    ("campaign", "campaign", ("runs",)),
    ("soak", "soak", ("runs",)),
    ("flaky", "flaky", ("runs",)),
    ("timing", "timing", ("runs",)),
    ("proof", "proof", ("runs",)),
    ("fresh-clone", "fresh_clone", ("runs",)),
    ("release-preflight", "release_preflight", ("runs",)),
    ("remote-deploy", "remote_deploy", ("runs-remote",)),
    ("rolling-upgrade", "rolling_upgrade", ("runs-upgrade",)),
    ("deploy-alias", "deploy_alias", ("deploy", "runs-remote")),
    ("unreal-command-runtime", "unreal_command", ("unreal",)),
    ("unreal-package", "unreal_package", ("unreal",)),
    ("unreal-recovery", "unreal_recovery", ("unreal",)),
    ("unreal-retention", "unreal_retention", ("unreal",)),
    ("unreal-fixture", "unreal_fixture", ("unreal",)),
    ("unreal-compare", "unreal_compare", ("unreal",)),
    ("matrix", "matrix", ()),
    ("sandbox", "sandbox", ("runs",)),
    ("docs-examples", "docs_examples", ("runs", "runs-remote", "runs-upgrade", "unreal", "deploy")),
)
GROUPS = {
    "Adapter import and enable": (("enable",), None),
    "Runs records, execution and judge": (("runs-noop-and-exec", "judge"), None),
    "Campaign": (("campaign",), None),
    "Soak": (("soak",), None),
    "Flaky tests": (("flaky",), None),
    "Timing": (("timing",), None),
    "Runs proof": (("proof",), None),
    "Fresh clone": (("fresh-clone",), None),
    "Release preflight": (("release-preflight",), None),
    "Remote deploy": (("remote-deploy",), "real deploy host"),
    "Remote docs publish": ((), "real docs-publish host"),
    "Remote device": ((), "real Batocera device"),
    "Rolling upgrade": (("rolling-upgrade",), "real service"),
    "Deploy and diff aliases": (("deploy-alias",), None),
    "Unreal command and runtime": (("unreal-command-runtime",), "real Unreal engine"),
    "Unreal package": (("unreal-package", "unreal-recovery", "unreal-retention", "unreal-compare"),
                       "real Unreal engine and package"),
    "Unreal fixture": (("unreal-fixture",), "real Unreal engine"),
    "Smoke matrix library": (("matrix",), "real container engine backend"),
    "Sandbox denials": (("sandbox",), None),
    "Recipe examples": (("docs-examples",), None),
}


RECIPE_ERROR = "recipe page problem"


def recipe_blocks(markdown):
    """Return the fenced blocks of a page as (first line number, info string, body lines)."""
    blocks, fence, info, start, body = [], None, "", 0, []
    for number, line in enumerate(markdown.splitlines(), 1):
        match = re.match(r"^(`{3,}|~{3,})[ \t]*(.*?)[ \t]*$", line)
        if fence is None:
            if match:
                fence, info, start, body = match.group(1), match.group(2), number, []
        elif (match and match.group(1)[0] == fence[0] and len(match.group(1)) >= len(fence)
              and not match.group(2)):
            blocks.append((start, info, body))
            fence = None
        else:
            body.append(line)
    assert fence is None, f"{RECIPE_ERROR}: unclosed code fence from line {start}"
    return blocks


EXPECT = re.compile(r"^# expect: exit (\d+)(?:, (verdict|text) (\S.*))?$")


def recipe_examples(page, markdown):
    """Split a page into runnable examples and blocks marked as not run.

    Every `sh` and `toml` block starts with `# example: NAME` (the suite runs it) or
    `# not run: REASON`. A `toml` block also names its file with `# file: PATH`. An `sh`
    block may state `# expect: exit N`, with `, verdict WORD` or `, text STRING` after it, on
    the lines that follow. A page with `sh test` blocks belongs to another harness and is
    skipped (the function returns None).
    """
    blocks = recipe_blocks(markdown)
    if any(info == "sh test" for _, info, _ in blocks):
        return None
    examples, skipped = [], []
    for index, (line, info, body) in enumerate(blocks):
        if info not in ("sh", "toml"):
            continue
        where = f"{RECIPE_ERROR}: {page} line {line}"
        first = body[0] if body else ""
        if match := re.fullmatch(r"# not run: (\S.*)", first):
            skipped.append((line, match.group(1)))
            continue
        match = re.fullmatch(r"# example: ([a-z0-9]+(?:-[a-z0-9]+)*)", first)
        assert match, f"{where}: the first line must be '# example: NAME' or '# not run: REASON'"
        example = {"page": page, "line": line, "name": match.group(1), "kind": info,
                   "text": "\n".join(body) + "\n", "file": None, "expect": None, "output": None}
        for row in body[1:]:
            if row.startswith("# file: "):
                path = row[len("# file: "):]
                assert info == "toml" and example["file"] is None, f"{where}: unexpected '# file:'"
                assert path and not path.startswith("/") and ".." not in path.split("/"), (
                    f"{where}: the file must be a relative path"
                )
                example["file"] = path
            elif row.startswith("# expect: "):
                assert info == "sh" and example["expect"] is None, f"{where}: unexpected '# expect:'"
                expect = EXPECT.fullmatch(row)
                assert expect, f"{where}: use '# expect: exit N' with an optional ', verdict WORD'"
                check = (expect.group(2), expect.group(3)) if expect.group(2) else None
                example["expect"] = {"exit": int(expect.group(1)), "check": check}
            else:
                break
        assert info == "sh" or example["file"], f"{where}: a toml example needs '# file: PATH'"
        following = blocks[index + 1] if index + 1 < len(blocks) else None
        if example["expect"] and following and following[1] == "text":
            example["output"] = "\n".join(following[2])
        examples.append(example)
    return examples, skipped


def mentions(output, word):
    """Whether a verdict word stands alone in the output (PASS is not PARTIAL PASS)."""
    guard = "" if word.startswith(("NOT ", "PARTIAL ")) else r"(?<!NOT )(?<!PARTIAL )"
    return re.search(guard + r"(?<![\w-])" + re.escape(word) + r"(?![\w-])", output) is not None


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def now_ms():
    return time.time_ns() // 1_000_000


def record(directory, arch, name, status, detail="", level=UNPROVEN):
    line = f"{status} {arch}/{name}"
    if detail:
        line += f": {detail}"
    print(line, flush=True)
    log = directory / "scenarios" / f"{name}.log"
    log.parent.mkdir(exist_ok=True)
    log.write_text(line + "\n")
    return {
        "name": name, "status": status, "level": level, "detail": detail,
        "log": log.relative_to(directory).as_posix(),
        "log_sha256": hashlib.sha256(log.read_bytes()).hexdigest(),
        "ended_ms": now_ms(),
    }


def expected_verdict(results):
    if any(row["status"] == "FAIL" for row in results) or not any(
        row["status"] == "PASS" for row in results
    ):
        return "FAIL"
    return "PARTIAL PASS" if any(row["status"] == "SKIP" for row in results) else "PASS"


def fallback_summary(arch, results):
    return {
        "schema": "runs-summary", "version": 1, "run_id": f"container-{arch}",
        "campaign": "container-proof", "source_id": None, "tree_hash": None,
        "verdict": expected_verdict(results),
        "rows": [{
            "id": row["name"], "verdict": row["status"], "area": row["name"],
            "code": None if row["status"] == "PASS" else "check_failed",
            "text": (row["detail"] or "passed")[:200],
            "log": row["log"], "log_sha256": row["log_sha256"], "ended_ms": row["ended_ms"],
        } for row in results if row["status"] != "SKIP"],
        "areas_declared": [row["name"] for row in results],
        "areas_covered": [row["name"] for row in results if row["status"] == "PASS"],
        "finished_ms": now_ms(),
    }


def validate_summary(summary, schema):
    assert set(schema["required"]) <= summary.keys() <= schema["properties"].keys(), summary
    for key in ("schema", "version"):
        assert summary[key] == schema["properties"][key]["const"], summary
    assert re.fullmatch(schema["properties"]["run_id"]["pattern"], summary["run_id"]), summary
    assert summary["verdict"] in schema["properties"]["verdict"]["enum"], summary
    for key in ("campaign", "run_id"):
        assert isinstance(summary[key], str), summary
    for key in ("source_id", "tree_hash"):
        assert summary[key] is None or isinstance(summary[key], str), summary
    for key in ("areas_declared", "areas_covered"):
        assert isinstance(summary[key], list) and all(isinstance(area, str) for area in summary[key])
    if "proof_level" in summary:
        assert summary["proof_level"] in schema["properties"]["proof_level"]["enum"]
    maximum = schema["$defs"]["milliseconds"]["maximum"]
    assert type(summary["finished_ms"]) is int and 0 <= summary["finished_ms"] <= maximum
    assert isinstance(summary["rows"], list), summary
    row_schema = schema["$defs"]["row"]
    for row in summary["rows"]:
        assert set(row_schema["required"]) <= row.keys() <= row_schema["properties"].keys(), row
        for key in ("id", "log", "text") + (("area",) if "area" in row else ()):
            assert isinstance(row[key], str), row
        assert row["verdict"] in row_schema["properties"]["verdict"]["enum"], row
        assert row["code"] in row_schema["properties"]["code"]["enum"], row
        assert (row["verdict"] == "PASS") == (row["code"] is None), row
        assert len(row["text"]) <= row_schema["properties"]["text"]["maxLength"], row
        assert re.fullmatch(row_schema["properties"]["log_sha256"]["pattern"], row["log_sha256"]), row
        assert type(row["ended_ms"]) is int and 0 <= row["ended_ms"] <= summary["finished_ms"], row


def proof_levels(work):
    scenarios = [name for name, _, _ in SCENARIOS]
    arches = ["x86_64", "aarch64"]
    results = {}
    for arch in arches:
        path = work / arch / "scenarios.json"
        if path.is_file():
            results[arch] = json.loads(path.read_text())
    groups = []
    for group, (names, owner) in GROUPS.items():
        levels = {}
        for arch in arches:
            reports = {row["name"]: row for row in results.get(arch, {}).get("scenarios", [])}
            passed = [reports[name]["level"] for name in names
                      if name in reports and reports[name]["status"] == "PASS"]
            levels[arch] = (UNENFORCED if UNENFORCED in passed else CONTAINER) if passed else UNPROVEN
        groups.append({
            "group": group, "scenarios": list(names), **levels,
            "missing": f"owner-seen ({owner})" if owner else None,
        })
    write_json(work / "proof-levels.json", {"architectures": results, "groups": groups})
    table = [
        "| Group | x86_64 | aarch64 | Still open |",
        "| --- | --- | --- | --- |",
    ]
    for row in groups:
        table.append(f'| {row["group"]} | {row["x86_64"]} | {row["aarch64"]} | {row["missing"] or "—"} |')
    (work / "proof-levels.md").write_text("\n".join(table) + "\n")
    assert {name for names, _ in GROUPS.values() for name in names} == set(scenarios)


if __name__ == "__main__":
    if sys.argv[1] == "names":
        print("\n".join(name for name, _, _ in SCENARIOS))
    else:
        proof_levels(Path(sys.argv[1]))
