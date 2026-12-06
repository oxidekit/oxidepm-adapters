import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess


def checksum(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def executable(path, text):
    path.write_text(text)
    path.chmod(0o700)


def campaign_spec(path, name, rows, areas=()):
    spec = f"name = {json.dumps(name)}\n"
    if areas:
        spec += f"areas = {json.dumps(areas)}\n"
    for row_id, area, argv, timeout, marker in rows:
        spec += f"""
[[rows]]
id = {json.dumps(row_id)}
argv = {json.dumps(argv)}
timeout_secs = {timeout}
pass_line = {json.dumps(marker)}
"""
        if area:
            spec += f"area = {json.dumps(area)}\n"
    path.write_text(spec)


class RunsCases:
    def noop_and_exec(self):
        state = self.adapter_state("runs")
        record = self.result("runs", "noop", "container-noop")
        assert record["state"] == "passed", record
        rows = self.result("runs", "list", "--campaign", "container-noop")["runs"]
        assert len(rows) == 1 and rows[0]["run_id"] == record["run_id"], rows

        cap = self.result("runs-exec", "container-cap", "--wall", "1", "--", "sleep", "60", code=1)
        assert cap["state"] == "capped" and cap["detail"]["reason"] == "wall cap reached", cap

        assert self.result("runs", "verify")["records"] >= 3
        chain = state / "runs/records.jsonl"
        original = chain.read_bytes()
        changed = original.replace(b"container-noop", b"container-edit", 1)
        assert changed != original
        try:
            chain.write_bytes(changed)
            refusal = self.result("runs", "verify", code=1)
            assert refusal["error"] == "record line 2: chain break", refusal
        finally:
            chain.write_bytes(original)
        self.result("runs", "verify")

    def judge(self):
        for script, code, verdict in (
            ("echo unrelated", 1, "FAIL"),
            ("echo 'BUILD OK'", 0, "PASS"),
        ):
            record = self.result(
                "runs-exec", "container-judge", "--pass-line", "^BUILD OK$",
                "--", "sh", "-c", script, code=code,
            )
            summary = self.evidence("runs", record["detail"])
            assert summary["verdict"] == verdict, summary
            row = summary["rows"][0]
            assert row["verdict"] == verdict, row
            assert row["code"] == ("pass_line_missing" if code else None), row

    def campaign(self):
        spec = Path("campaign.toml")
        areas = ("smoke", "build", "verify")
        rows = [
            ("one", "smoke", ["sh", "-c", "echo one >> order; echo OK"], 20, "^OK$"),
            ("two", "build", ["sh", "-c", """
if [ ! -e attempted ]; then
    touch attempted
    echo $$ > row.pid
    exec sleep 120
fi
echo two >> order
echo OK
"""], 150, "^OK$"),
            ("three", "verify", ["sh", "-c", "echo three >> order; echo OK"], 20, "^OK$"),
        ]
        campaign_spec(spec, "container-campaign", rows, areas)
        original = spec.read_bytes()
        with self.invocation("runs-campaign", "start", spec) as call:
            child = self.wait_for("the interrupted campaign row", lambda: self.read_pid(Path("row.pid")))
            try:
                self.kill_adapter_for(child)
                stdout, stderr = call.communicate(timeout=45)
                assert call.returncode != 0, (stdout, stderr)
            finally:
                self.end_pid(child)
        unfinished = self.failure("runs-campaign", "resume", "container-campaign")
        assert unfinished.returncode == 3
        assert "--rerun-interrupted" in (unfinished.stdout + unfinished.stderr), unfinished
        resume = ("runs-campaign", "resume", "container-campaign", "--rerun-interrupted")
        spec.write_bytes(original + b"\n# Edited scope\n")
        changed = self.failure(*resume)
        assert changed.returncode == 3 and "spec file differs" in (changed.stdout + changed.stderr), changed
        spec.write_bytes(original)
        result = self.result(*resume)
        assert result["verdict"] == "PASS", result
        assert Path("order").read_text().splitlines() == ["one", "two", "three"]
        summary = self.evidence("runs", result)
        assert [row["id"] for row in summary["rows"]] == ["one", "two", "three"], summary
        assert all(row["verdict"] == "PASS" for row in summary["rows"]), summary

        campaign_spec(spec, "container-partial", rows, areas)
        partial = self.result("runs-campaign", "start", spec, "--only", "smoke")
        assert partial["verdict"] == "PARTIAL PASS", partial
        assert self.evidence("runs", partial)["areas_covered"] == ["smoke"]

    def soak(self):
        self.start_app("soak-worker", "sleep", ["90"], adapter="runs")
        self.wait_for("soak worker metrics", lambda: self.app("soak-worker").get("tree", {}).get("memory_bytes"))
        Path("results").mkdir()
        executable(Path("local-check"), "#!/bin/sh\nexit 0\n")
        report = self.result(
            "runs-soak", "watch", "nightly", "--app", "soak-worker", "--disk-dir", "results",
            "--slice", "3", "--interval", "1", "--max-rss-mib", "0.00001", "--", "./local-check",
        )
        assert [alarm["code"] for alarm in report["alarms"]] == ["max.rss"], report
        assert self.result("runs-soak", "show", "nightly")["alarms"] == report["alarms"]
        assert self.result("runs-soak", "series", "nightly", "--last", "1")["samples"]

    def flaky(self):
        executable(Path("run-timing-test"), """#!/bin/sh
set -eu
n=0
if [ -f counter ]; then read -r n < counter; fi
n=$((n + 1))
echo "$n" > counter
case $(((n - 1) % 10 + 1)) in
    2|5|9) echo 'test sample ... FAILED'; exit 1 ;;
    *) echo 'test sample ... ok' ;;
esac
""")
        report = self.result(
            "runs-flaky", "scan", "timing", "--runs", "20", "--", "./run-timing-test", code=1
        )
        test, = report["tests"]
        assert test["verdict"] == "flaky" and test["pass_rate"] == 0.70, test
        assert test["failed_runs"] == [2, 5, 9, 12, 15, 19], test

    def timing(self):
        for filename in ("baseline.sh", "candidate.sh"):
            executable(Path(filename), "#!/bin/sh\nsleep 0.25\necho 'BUILD OK'\n")
        spec = self.readme_example("name = \"build\"\nrounds = 3")
        Path("compare.toml").write_text(spec)
        report = self.result("runs-timing", "pair", "compare.toml")
        assert report["verdict"] == "noise", report
        assert len(report["runs"]) == 6, report

    def proof(self):
        spec = Path("proof.toml")
        shutil.copyfile(self.tests / "runs-examples/proof-sample.toml", spec)
        report = self.result("runs-proof", "run", spec)
        assert report["verdict"] == "PASS", report
        spec.write_text(spec.read_text().replace("READY \"glyph=", "WAITING \"glyph=", 1))
        missing = self.result("runs-proof", "run", spec, code=1)
        assert missing["verdict"] == "FAIL", missing
        assert any(row["code"] == "pass_line_missing" for row in self.evidence("runs", missing)["rows"]), missing

    def fresh_clone(self):
        source = Path("..").resolve() / "local-repository"
        source.mkdir()
        executable(source / "smoke.sh", "#!/bin/sh\necho 'SMOKE OK'\n")
        self.commit_fixture(source, "smoke.sh", init=True)
        Path("release-patterns.txt").write_text("^PLANTED_MARKER$\n")
        spec = Path("fresh.toml")
        example = self.readme_example("name = \"smoke\"\nsource = \"../local-repository\"")
        example = example.replace("make smoke && echo 'SMOKE OK'", "./smoke.sh")
        spec.write_text(example)
        clean = self.result("runs-fresh", "clone", spec)
        assert self.evidence("runs", clean)["verdict"] == "PASS", clean
        spec.write_text(example.replace("./smoke.sh", "./smoke.sh && touch dirty"))
        dirty = self.result("runs-fresh", "clone", spec, code=1)
        summary = self.evidence("runs", dirty)
        assert summary["verdict"] == "FAIL", summary
        assert any(row["code"] == "dirty_after_smoke" for row in summary["rows"]), summary

    def release_preflight(self):
        repo = Path("repo")
        repo.mkdir()
        (repo / "VERSION").write_text('version = "1.2.3"\n')
        (repo / "CHANGELOG").write_text("# Releases\n## 1.2.3\n")
        self.commit_fixture(repo, "VERSION", "CHANGELOG", init=True)
        self.git(repo, "tag", "fixture-base")
        (repo / "notes.txt").write_text("PLANTED_MARKER\n")
        self.commit_fixture(repo, "notes.txt")
        artifact = Path("artifacts")
        artifact.mkdir()
        (artifact / "app.txt").write_text("fixture payload\n")
        Path("patterns.txt").write_text("^PLANTED_MARKER$\n")

        evidence = self.result(
            "runs-exec", "release-tests", "--source", self.git(repo, "rev-parse", "HEAD"),
            "--tree", self.git(repo, "rev-parse", "HEAD^{tree}"), "--pass-line", "^OK$",
            "--", "echo", "OK",
        )
        run_state = self.adapter_state("runs")
        shutil.copyfile(run_state / evidence["detail"]["summary"], "tests.json")
        Path("fresh.toml").write_text("""
name = "release-fresh"
source = "repo"

[[steps]]
id = "smoke"
argv = ["echo", "OK"]
timeout_secs = 10
pass_line = "^OK$"
""")
        fresh = self.result("runs-fresh", "clone", "fresh.toml")
        shutil.copyfile(run_state / fresh["summary"], "fresh.json")
        shutil.copyfile(self.tests / "runs-examples/release-sample.toml", "release.toml")
        report = self.result("runs-release", "preflight", "release.toml", code=1)
        assert report["verdict"] == "FAIL", report
        failures = [check for check in report["checks"] if check["status"] == "FAIL"]
        assert [(check["id"], check["code"]) for check in failures] == [("scan", "scan_hits")], failures

    def sandbox(self):
        if "runs" in self.unenforced:
            return "no enforcement (Runs sandbox requirements are unavailable)"
        assert self.status["landlock_unix_connect"] and self.status["seccomp"], self.status
        target = self.work / "outside-project"
        target.write_text("original\n")
        probe = """import errno, pathlib, socket, sys
if sys.argv[1] == 'write':
    operation = lambda: pathlib.Path(sys.argv[2]).write_text('changed')
else:
    operation = lambda: socket.socket(socket.AF_INET, socket.SOCK_STREAM)
try:
    operation()
except OSError as error:
    if error.errno in (errno.EACCES, errno.EPERM):
        print('DENIED', error.errno)
        sys.exit(0)
    raise
raise SystemExit('operation was allowed')
"""
        executable(Path("sandbox-probe.py"), probe)
        for operation in ("write", "network"):
            command = ("python3", "sandbox-probe.py", operation, target)
            assert "operation was allowed" in self.command(*command, code=1).stderr
            target.write_text("original\n")
            record = self.result(
                "runs-exec", f"deny-{operation}", "--pass-line", "^DENIED (1|13)$", "--", *command,
            )
            assert self.evidence("runs", record["detail"])["verdict"] == "PASS"
        assert target.read_text() == "original\n"
