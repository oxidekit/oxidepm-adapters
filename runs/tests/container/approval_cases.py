import fcntl
import os
from pathlib import Path
import pty
import subprocess
import termios

from run_cases import checksum, executable


HOST = "fixture.invalid"


def without_transport_options(steps):
    normalized = []
    for step in steps:
        argv = step["argv"][step["argv"].index("--"):]
        command = step["command"].replace("GIT_OPTIONAL_LOCKS=0 git", "git")
        normalized.append({**step, "command": command, "argv": [*argv[:-1], command]})
    return normalized


class ApprovalCases:
    def approve(self, approval_id):
        assert self.json("approvals", "show", approval_id)["state"] == "pending"

        def terminal():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        master, slave = pty.openpty()
        try:
            with subprocess.Popen(
                ["oxidepm", "approvals", "approve", approval_id],
                stdin=slave, stdout=slave, stderr=subprocess.PIPE, preexec_fn=terminal,
            ) as approval:
                try:
                    os.write(master, b"approve\n")
                    _, stderr = approval.communicate(timeout=30)
                    assert approval.returncode == 0, stderr
                finally:
                    if approval.poll() is None:
                        approval.kill()
        finally:
            os.close(slave)
            os.close(master)
        assert self.json("approvals", "show", approval_id)["state"] == "approved"

    def remote_deploy(self):
        deploy = ("runs-remote", "deploy", HOST, "--cwd", "/srv/fixture", "--branch", "main")
        records = self.adapter_state("runs-remote") / "runs/records.jsonl"
        plan = self.result(*deploy)
        assert plan["dry_run"] and all(step["exit_code"] is None for step in plan["steps"]), plan
        assert not records.exists()
        pending = self.result(*deploy, "--request")
        assert pending["previous_commit"] == "1234567890123456789012345678901234567890", pending
        approval_id = pending["approval_id"]
        self.approve(approval_id)
        approved = (*deploy, "--approval", approval_id)
        applied = self.result(*approved)
        assert applied["run"]["state"] == "passed", applied
        assert [step["stdout"] for step in applied["steps"]] == [
            "fixture checkout updated\n", "fixture apps restarted\n"
        ], applied
        assert self.json("approvals", "show", approval_id)["state"] == "consumed"
        before = records.read_bytes()
        refusal = self.result(*approved, code=1)
        assert "consumed" in refusal["error"], refusal
        assert records.read_bytes() == before

    def deploy_alias(self):
        options = ("--cwd", "/srv/a'b", "--branch", "main")
        old = self.result("--dry-run", "deploy", HOST, *options)
        new = self.result("runs-remote", "deploy", HOST, *options)
        notice = old.pop("notice")
        assert "oxidepm runs-remote deploy" in notice and "oxidepm runs-remote diff" in notice
        assert old["dry_run"] == new["dry_run"] is True
        assert without_transport_options(old["steps"]) == without_transport_options(new["steps"])
        first = old["steps"][0]
        expected = """cd '/srv/a'"'"'b' && git pull origin -- 'main'"""
        assert first["argv"] == ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", HOST, expected]
        for verb in ("deploy", "diff"):
            invalid = self.result(verb, "--", "-fixture", code=2)
            assert invalid["error"] == "Invalid SSH host", invalid
        invalid = self.result("deploy", HOST, "--branch", "-fixture", code=2)
        assert invalid["error"] == "Invalid Git branch name", invalid

        failure = self.result("deploy", HOST, "--restart", "broken", code=3)
        assert failure["notice"] == notice and failure["branch"] == "main", failure
        steps = failure["steps"]
        assert [step["step"] for step in steps] == ["resolve_branch", "git_pull", "restart"], steps
        assert [step["exit_code"] for step in steps] == [0, 0, 1], steps
        assert steps[-1]["stderr"] == "fixture restart refused\n", steps

        args = ("diff", HOST, "--cwd", "/srv/a'b")
        old = self.result(*args)
        new = self.result("runs-remote", *args)
        assert old.pop("notice") == notice
        for step in new["steps"]:
            assert "GIT_OPTIONAL_LOCKS=0 git" in step["command"], step
            assert step["argv"][4:7] == ["-o", "StrictHostKeyChecking=yes", "-a"], step
        assert without_transport_options(old["steps"]) == without_transport_options(new["steps"])
        assert [step["stdout"] for step in old["steps"]] == [
            "1234567 fixture commit\n", "", " fixture.txt | 1 +\n",
        ], old
        preview = self.result("--dry-run", *args)
        assert preview["dry_run"] is True and preview["notice"] == notice
        assert [step["argv"] for step in preview["steps"]] == [step["argv"] for step in old["steps"]]
        assert all(step["exit_code"] is None for step in preview["steps"])

    def rolling_upgrade(self):
        old = "#!/bin/sh\necho previous > version-$1\nexec sleep 120\n"
        good = "#!/bin/sh\necho updated > version-$1\nexec sleep 120\n"
        bad = "#!/bin/sh\necho failed > version-$1\nexit 7\n"
        for label, artifact_text, code in (("good", good, 0), ("bad", bad, 1)):
            app = f"upgrade-{label}"
            target = Path(app)
            executable(target, old)
            executable(Path("artifact"), artifact_text)
            self.start_app(app, str(target.resolve()), [app], adapter="runs-upgrade")
            version = Path(f"version-{app}")
            self.wait_for(f"{app} to start", version.is_file)
            Path("upgrade.toml").write_text(f"""
name = "{app}"
new_sha256 = "{checksum(Path("artifact"))}"
gate_secs = 35
stable_secs = 1

[[instances]]
app = "{app}"
target = "{app}"
artifact = "artifact"
""")
            args = ("runs-upgrade", "rolling", "upgrade.toml")
            pending = self.result(*args, "--request")
            approval_id = pending["approval_id"]
            self.approve(approval_id)
            report = self.result(*args, "--approval", approval_id, code=code)
            assert report["instances"][0]["state"] == ("upgraded" if code == 0 else "rolled_back"), report
            assert self.json("approvals", "show", approval_id)["state"] == "consumed"
            assert target.read_text() == (good if code == 0 else old)
            assert version.read_text() == ("updated\n" if code == 0 else "previous\n")
            if code == 0:
                assert Path(f"{app}.prev-{app}").read_text() == old
