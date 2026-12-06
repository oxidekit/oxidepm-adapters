from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import traceback

from approval_cases import ApprovalCases
from results import (
    CONTAINER, SCENARIOS, UNENFORCED, expected_verdict, fallback_summary, mentions, record,
    recipe_examples, validate_summary, write_json,
)
from run_cases import RunsCases, campaign_spec, checksum
from unreal_cases import UnrealCases


TESTS = Path("/tests")
ADAPTERS = ("runs", "runs-remote", "runs-upgrade", "unreal", "deploy", "ledger", "guard")
RECIPE_PAGES = (
    "build-and-check-an-unreal-package.md", "deploy-to-a-batocera-device.md",
    "deploy-to-runs-remote.md", "find-flaky-tests.md", "gate-a-release.md", "publish-docs.md",
    "roll-out-an-upgrade-one-instance-at-a-time.md", "run-a-soak-with-caps-and-resume.md",
)
# Stands in for the engine path that the pages show.
PAGE_ENGINE = "/opt/engine-view"
# Approving needs a terminal, so the recipe commands reach this wrapper first.
APPROVAL_SHIM = r"""#!/usr/bin/env python3
import fcntl, os, pty, select, subprocess, sys, termios

REAL = "/usr/local/bin/oxidepm"
if sys.argv[1:3] != ["approvals", "approve"]:
    os.execv(REAL, [REAL, *sys.argv[1:]])


def terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


master, slave = pty.openpty()
shown = b""
with subprocess.Popen([REAL, *sys.argv[1:]], stdin=slave, stdout=slave, stderr=subprocess.PIPE,
                      preexec_fn=terminal) as call:
    sent = False
    while call.poll() is None or select.select([master], [], [], 0)[0]:
        if select.select([master], [], [], 0.2)[0]:
            try:
                chunk = os.read(master, 4096)
            except OSError:
                break
            shown += chunk
            if not sent and b"to confirm: " in shown:
                os.write(master, b"approve\n")
                sent = True
    _, errors = call.communicate(timeout=30)
sys.stdout.write(shown.decode(errors="replace").replace("\r\n", "\n"))
sys.stderr.write(errors.decode(errors="replace"))
sys.exit(call.returncode)
"""


def command(*args, code=0, timeout=90, cwd=None, env=None):
    result = subprocess.run(args, text=True, capture_output=True, timeout=timeout, cwd=cwd, env=env)
    assert result.returncode == code, (
        f"{args} exited {result.returncode}, expected {code}\n{result.stdout}{result.stderr}"
    )
    return result


def cli(*args, code=0):
    return command("oxidepm", *args, code=code)


def cli_json(*args, code=0):
    return json.loads(cli("--json", *args, code=code).stdout)


def eventually(description, check):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {description}")


def assert_subset(expected, actual):
    if isinstance(expected, dict):
        for key, value in expected.items():
            assert key in actual, (key, actual)
            assert_subset(value, actual[key])
    else:
        assert expected == actual, (expected, actual)


def assert_consent(preview, grant, fingerprint):
    host = grant["host"]
    level = "may stop, restart and reload apps" if host["level"] == "lifecycle" else "read"
    expected = {
        "host": [level],
        "network": ["none." if grant["network"]["mode"] == "none" else "outbound"],
        "programs": [{
            "none": "none.",
            "named": "only " + ", ".join(grant["spawn"].get("names", [])) + ".",
            "any": "ANY program.",
        }[grant["spawn"]["mode"]]],
        "memory": [f'{grant["memory_mb"]} MiB'],
    }
    if host["scope"] == "opted-in":
        expected["host"].append("Only the apps that list it.")
    if host.get("admission"):
        expected["host"].append("may set and clear app holds.")
    writes = grant["fs"]["write"]
    expected["files"] = [
        "writes nothing" if not writes else
        "writes only its own directory" if writes == ["$STATE"] else
        "writes " + ", ".join(writes)
    ]
    if sockets := grant.get("connect_env_socket"):
        expected["sockets"] = ["connects to UNIX sockets from " + ", ".join(sockets)]
    lines = [line.split(maxsplit=1) for line in preview.splitlines() if line.strip()]
    for field, fragments in expected.items():
        assert any(row[0] == field and len(row) == 2 and
                   all(fragment in row[1] for fragment in fragments) for row in lines), (
            field, fragments, preview
        )
    assert fingerprint in preview, preview


class Suite(RunsCases, ApprovalCases, UnrealCases):
    tests = TESTS
    command = staticmethod(command)
    json = staticmethod(cli_json)
    wait_for = staticmethod(eventually)

    def __init__(self, arch, work):
        self.arch = arch
        self.work = work
        self.state = work / "state"
        self.daemon = None
        self.unenforced = set()
        self.status = None
        self.enabled = set()
        self.enforced = {}
        self.output = None

    def start(self):
        os.environ.update(
            HOME=str(self.work), OXIDEPM_HOME=str(self.state), TMPDIR=str(self.work), NO_COLOR="1"
        )
        self.state.mkdir(mode=0o700)
        with (self.work / "daemon.log").open("w") as log:
            self.daemon = subprocess.Popen(["oxidepmd"], stdout=log, stderr=log)

        def ready():
            assert self.daemon.poll() is None, "daemon exited during startup"
            result = subprocess.run(
                ["oxidepm", "--json", "status", "--daemon"], capture_output=True, text=True, timeout=30
            )
            return json.loads(result.stdout).get("sandbox") if result.returncode == 0 else None

        self.status = eventually("daemon sandbox status", ready)
        print(json.dumps({"sandbox": self.status}, sort_keys=True), file=sys.stderr)

    def stop(self):
        if self.daemon is not None and self.daemon.poll() is None:
            self.daemon.terminate()
            try:
                self.daemon.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.daemon.kill()
                self.daemon.wait()
                raise

    def enable(self):
        self.start()
        bundle = TESTS / "bundle"
        index = json.loads((bundle / "index.json").read_text())
        entries = {entry["name"]: entry["releases"][0] for entry in index["adapters"]}
        assert set(entries) == set(ADAPTERS), sorted(entries)
        for name in ADAPTERS:
            entry = entries[name]
            sha = entry["artifacts"][f"{self.arch}-unknown-linux-gnu"]["sha256"]
            archive = bundle / f'{name}-{entry["version"]}.tar.gz'
            cli("adapter", "import", archive, "--sha256", sha, "--allow-reserved-name")
            info = cli_json("adapter", "info", name)
            assert info["enabled"] is False, info
            grant = json.loads((TESTS / "manifests" / f"{name}.json").read_text())["permissions"]
            fingerprint = info["fingerprint"]
            preview = cli("adapter", "enable", name, code=2)
            assert "needs your consent" in preview.stderr and fingerprint in preview.stderr
            assert_consent(preview.stdout, grant, fingerprint)

            args = ("--json", "adapter", "enable", name, "--accept", fingerprint)
            enabled = subprocess.run(["oxidepm", *args], text=True, capture_output=True, timeout=90)
            if enabled.returncode != 0:
                requirements = set(grant["requires_enforcement"])
                caps = self.status
                missing = (("network" in requirements and
                            not (caps["seccomp"] and caps["landlock_unix_connect"])) or
                           (requirements.intersection({"fs_read", "fs_write", "spawn"}) and
                            caps["landlock_abi"] is None))
                refusal = (f"E_ADAPTER_INVALID: {name} requires the sandbox to enforce" in enabled.stderr or
                           f"E_ADAPTER_UNAVAILABLE: the sandbox self-test of '{name}' failed: "
                           "oxidepm-sandbox: this system cannot enforce" in enabled.stderr)
                unsupported_launcher = (
                    not caps["landlock_abi"] and not caps["seccomp"]
                    and f"the sandbox self-test of '{name}' failed: the sandbox launcher failed "
                    in enabled.stderr
                )
                assert missing and ((refusal and "--allow-unenforced" in enabled.stderr)
                                    or unsupported_launcher), (
                    f"{name} enable failed: {enabled.stdout}{enabled.stderr}"
                )
                print(f"{name}: {enabled.stderr.strip()}", file=sys.stderr)
                if unsupported_launcher:
                    self.describe_launcher_execution()
                enabled = cli(*args, "--allow-unenforced")
                self.unenforced.add(name)

            def available():
                state = cli_json("adapter", "info", name)
                return state if state["enabled"] and state["state"] in ("ready", "stopped") else None

            info = eventually(f"{name} to be enabled", available)
            assert_subset(grant, info["grant"])
            evidence = json.loads(enabled.stdout)
            self.enforced[name] = evidence["enforced"]
            self.enabled.add(name)
            if name not in self.unenforced:
                assert set(grant["requires_enforcement"]).issubset(evidence["enforced"]), evidence

    def describe_launcher_execution(self):
        launcher = "/usr/local/bin/oxidepm-sandbox"
        with open(launcher, "rb") as executable:
            for path in (launcher, f"/proc/self/fd/{executable.fileno()}"):
                probe = subprocess.run(
                    [path], text=True, capture_output=True, close_fds=False, timeout=15,
                )
                print(f"sandbox launcher at {path} exited {probe.returncode}: {probe.stderr.strip()}",
                      file=sys.stderr)

    def result(self, *args, code=0):
        return self.json(*args, code=code)["result"]

    def failure(self, *args):
        result = subprocess.run(["oxidepm", "--json", *args], capture_output=True, text=True, timeout=90)
        assert result.returncode != 0, (args, result.stdout)
        return result

    def adapter_state(self, name):
        return self.state / "adapters" / "state" / name

    def evidence(self, name, result):
        path = self.adapter_state(name) / result["summary"]
        assert checksum(path) == result["summary_sha256"], result
        return json.loads(path.read_text())

    def readme_example(self, opening):
        markdown = (TESTS / "runs-readme.md").read_text()
        examples = re.findall(r"^```toml\n(.*?)^```$", markdown, re.MULTILINE | re.DOTALL)
        example, = (example for example in examples if example.startswith(opening))
        return example

    def git(self, cwd, *args):
        env = {
            **os.environ, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_AUTHOR_NAME": "Fixture", "GIT_COMMITTER_NAME": "Fixture",
            "GIT_AUTHOR_EMAIL": "fixture@example.test", "GIT_COMMITTER_EMAIL": "fixture@example.test",
        }
        return command("git", *args, cwd=cwd, env=env).stdout.strip()

    def commit_fixture(self, cwd, *paths, init=False):
        if init:
            self.git(cwd, "init", "--quiet", "--initial-branch=fixture")
        self.git(cwd, "add", "--", *paths)
        self.git(cwd, "commit", "--quiet", "-m", "Save fixture")

    def app(self, name):
        return next((app for app in self.json("status")["apps"] if app["name"] == name), {})

    def start_app(self, name, program, argv, *, mode="cmd", adapter, options=None, env=None):
        spec = {
            "id": 0, "name": name, "mode": mode, "command": program,
            "args": argv, "cwd": str(Path.cwd()), "created_at": "2000-01-01T00:00:00Z",
            "env": env or {}, "adapters": {adapter: options or {}},
            "restart_policy": {
                "auto_restart": False, "max_restarts": 0, "restart_delay_ms": 1000,
                "crash_window_secs": 60,
            },
        }
        request = {"protocol": 2, "request_id": name, "request": {"type": "start", "spec": spec}}
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(45)
            conn.connect(str(self.state / "daemon.sock"))
            conn.sendall((json.dumps(request) + "\n").encode())
            with conn.makefile() as stream:
                reply = json.loads(stream.readline())["response"]
        assert reply["type"] == "started", reply

    @contextmanager
    def invocation(self, *args):
        with subprocess.Popen(
            ["oxidepm", "--json", *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) as call:
            try:
                yield call
            finally:
                if call.poll() is None:
                    call.kill()

    @staticmethod
    def read_pid(path):
        if path.is_file() and (value := path.read_text().strip()).isdecimal():
            pid = int(value)
            assert pid > 1
            return pid
        return None

    @staticmethod
    def process_parent(pid):
        return int(Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()[1])

    def kill_adapter_for(self, fixture):
        adapter = self.process_parent(fixture)
        assert adapter > 1 and self.process_parent(adapter) == self.daemon.pid, adapter
        os.kill(adapter, signal.SIGKILL)

    @staticmethod
    def end_pid(pid):
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    def docs_engine(self, project):
        engine = project.with_name(project.name + "-engine")
        root = engine / "Engine"
        (root / "Build").mkdir(parents=True, exist_ok=True)
        (root / "Build/Build.version").write_text(
            '{"MajorVersion":5,"MinorVersion":5,"PatchVersion":1}'
        )
        self.install_unreal_fixture(root / "Build/BatchFiles/Linux/Build.sh", "fake-ubt")
        self.install_unreal_fixture(root / "Build/BatchFiles/RunUAT.sh", "fake-uat")
        return engine

    def docs_packaged_games(self, project):
        for name in ("Baseline.sh", "Candidate.sh"):
            self.install_unreal_fixture(
                project / name, "fake-packaged-game",
                "export FAKE_MARKER='FIXTURE_MARKER: PASS' FAKE_DELAY_SECONDS=0.25",
            )

    def docs_examples(self):
        """Run every marked example on the recipe pages and check what each page states."""
        pages = {}
        for page in sorted((TESTS / "docs/recipes").glob("*.md")):
            parsed = recipe_examples(page.name, page.read_text())
            if parsed is not None:
                pages[page.name] = parsed
        assert set(pages) == set(RECIPE_PAGES), sorted(pages)
        shim = self.work / "shim"
        shim.mkdir()
        (shim / "oxidepm").write_text(APPROVAL_SHIM)
        (shim / "oxidepm").chmod(0o755)
        env = {
            **os.environ, "PATH": f"{shim}:{os.environ['PATH']}", "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_AUTHOR_NAME": "Fixture",
            "GIT_COMMITTER_NAME": "Fixture", "GIT_AUTHOR_EMAIL": "fixture@example.test",
            "GIT_COMMITTER_EMAIL": "fixture@example.test",
        }
        preludes = {"unreal-compare": self.docs_packaged_games}
        samples = self.output / "docs-examples"
        samples.mkdir()
        owners = {}
        stale = []
        for page, (examples, skipped) in pages.items():
            assert examples, f"{page} has no example"
            seen = {}
            last = {}
            for example in examples:
                name = example["name"]
                assert owners.setdefault(name, page) == page, f"example {name} is on two pages"
                project = Path(name).resolve()
                if name not in seen:
                    project.mkdir()
                    if prelude := preludes.get(name):
                        prelude(project)
                seen[name] = seen.get(name, 0)
                where = f"{page} line {example['line']} ({name})"
                if example["kind"] == "toml":
                    target = project / example["file"]
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text(example["text"])
                    continue
                body = example["text"]
                for token, key in (("APPROVAL_ID", "approval"), ("PLAN_ID", "plan")):
                    if re.search(rf"\b{token}\b", body):
                        assert key in last, f"{where}: no {token} was printed before this block"
                        body = re.sub(rf"\b{token}\b", last[key], body)
                if PAGE_ENGINE in body:
                    body = body.replace(PAGE_ENGINE, str(self.docs_engine(project)))
                expect = example["expect"] or {"exit": 0, "check": None}
                # The daemon limits how often an adapter may ask for a change. A refused single
                # command changed nothing, so it can run again when the limit has refilled.
                for attempt in range(12):
                    done = subprocess.run(
                        ["sh", "-ec", body], cwd=project, env=env, text=True, timeout=300,
                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                    )
                    refused = "E_RATE_LIMITED" in done.stdout and body.count("oxidepm ") == 1
                    if done.returncode == expect["exit"] or not refused:
                        break
                    time.sleep(15)
                output = done.stdout
                assert done.returncode == expect["exit"], (
                    f"{where}: exit {done.returncode}, the page states {expect['exit']}\n{output}"
                )
                if check := expect["check"]:
                    kind, word = check
                    found = mentions(output, word) if kind == "verdict" else word in output
                    assert found, f"{where}: the output lacks the {kind} '{word}'\n{output}"
                    if example["output"] is not None and word not in example["output"]:
                        stale.append(f"{where}: the sample output on the page lacks the {kind} '{word}'")
                for key, pattern in (("approval", r"apr_[0-9a-f]{32}"), ("plan", r"ret-\d+-[0-9a-f]+")):
                    if found_ids := re.findall(pattern, output):
                        last[key] = found_ids[-1]
                if example["expect"]:
                    seen[name] += 1
                    shown = output.replace(str(project) + "-engine", PAGE_ENGINE)
                    shown = shown.replace(str(project), f"/work/{name}")
                    shown = shown.replace(str(self.state), "/home/user/.oxidepm")
                    shown = shown.replace(str(self.work), "/work")
                    (samples / f"{Path(page).stem}.{name}.{seen[name]}.txt").write_text(shown)
            print(f"{page}: {len(examples)} blocks run, {len(skipped)} marked as not run",
                  file=sys.stderr)
        assert not stale, "\n".join(stale)

    def matrix(self):
        for name in ("oxidepm_adapter_runs_matrix", "plan", "matrix"):
            output = self.command(TESTS / "matrix" / name).stdout
            print(output, file=sys.stderr)
            if name == "matrix":
                assert "test two_cells_overlap_and_the_grid_and_evidence_keep_spec_order ... ok" in output
                assert "test a_missing_or_unavailable_backend_leaves_no_passing_cells ... ok" in output



def summarize(suite, output, results):
    schema = json.loads((TESTS / "schemas/runs-summary.schema.json").read_text())
    if "runs" not in suite.enabled:
        summary = fallback_summary(suite.arch, results)
    else:
        os.chdir(output)
        rows = [
            (row["name"], row["name"], ["cat", row["log"]], 10, "^PASS ")
            for row in results if row["status"] != "SKIP"
        ]
        campaign_spec(Path("judge.toml"), "container-proof", rows, [row["name"] for row in results])
        verdict = expected_verdict(results)
        judged = suite.result("runs-campaign", "start", "judge.toml", code=int(verdict == "FAIL"))
        assert judged["verdict"] == verdict, judged
        summary = suite.evidence("runs", judged)
        assert [row["id"] for row in summary["rows"]] == [row[0] for row in rows], summary
        for row in summary["rows"]:
            source = suite.adapter_state("runs") / row["log"]
            assert checksum(source) == row["log_sha256"], row
            dest = output / row["log"]
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, dest)
        suite.result("runs", "verify")
    validate_summary(summary, schema)
    write_json(output / "runs-summary.json", summary)


def main(arch):
    output = Path.cwd() / "results"
    output.mkdir()
    results = []
    failed = None
    with tempfile.TemporaryDirectory(prefix="proof.", dir=Path.home()) as directory:
        suite = Suite(arch, Path(directory))
        suite.output = output
        try:
            for name, method, adapters in SCENARIOS:
                project = suite.work / name
                project.mkdir()
                os.chdir(project)
                if failed:
                    results.append(record(output, arch, name, "SKIP", f"stopped after {failed}"))
                    continue
                try:
                    reason = getattr(suite, method)()
                except Exception as error:
                    why = next(iter(str(error).splitlines()), type(error).__name__)
                    results.append(record(output, arch, name, "FAIL", why))
                    failed = name
                    traceback.print_exc()
                else:
                    if reason:
                        results.append(record(output, arch, name, "SKIP", reason))
                    else:
                        missing = suite.unenforced.intersection(adapters)
                        level = UNENFORCED if missing else CONTAINER
                        results.append(record(output, arch, name, "PASS", level=level))
            write_json(output / "scenarios.json", {
                "sandbox": suite.status, "unenforced_adapters": sorted(suite.unenforced),
                "enforced": suite.enforced, "scenarios": results,
            })
            try:
                summarize(suite, output, results)
            except Exception:
                traceback.print_exc()
                write_json(output / "runs-summary.json", fallback_summary(arch, results))
                failed = failed or "summary"
            finally:
                log = suite.work / "daemon.log"
                if log.exists():
                    shutil.copyfile(log, output / log.name)
        finally:
            os.chdir(output)
            suite.stop()
    return int(failed is not None)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
