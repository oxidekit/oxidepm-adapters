import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import traceback


TESTS = Path("/tests")
ADAPTERS = ("runs", "runs-remote", "runs-upgrade", "unreal", "deploy", "ledger", "guard")


def command(*args, code=0, timeout=90):
    result = subprocess.run(args, text=True, capture_output=True, timeout=timeout)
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


class Suite:
    def __init__(self, arch, work):
        self.arch = arch
        self.work = work
        self.state = work / "state"
        self.daemon = None
        self.unenforced = set()
        self.status = None

    def start(self):
        os.environ.update(OXIDEPM_HOME=str(self.state), TMPDIR=str(self.work))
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

            args = ("adapter", "enable", name, "--accept", fingerprint)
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
                assert missing and refusal and "--allow-unenforced" in enabled.stderr, (
                    f"{name} enable failed: {enabled.stdout}{enabled.stderr}"
                )
                cli(*args, "--allow-unenforced")
                self.unenforced.add(name)

            def available():
                state = cli_json("adapter", "info", name)
                return state if state["enabled"] and state["state"] in ("ready", "stopped") else None

            info = eventually(f"{name} to be enabled", available)
            assert_subset(grant, info["grant"])


def main(arch):
    with tempfile.TemporaryDirectory(prefix="proof.", dir=Path.home()) as directory:
        suite = Suite(arch, Path(directory))
        try:
            suite.enable()
        except Exception as error:
            print(f"FAIL {arch}/enable: {str(error).splitlines()[0]}", flush=True)
            traceback.print_exc()
            if (suite.work / "daemon.log").exists():
                print((suite.work / "daemon.log").read_text(), file=sys.stderr)
            return 1
        finally:
            suite.stop()
    print(f"PASS {arch}/enable", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
