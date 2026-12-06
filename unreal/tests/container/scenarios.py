from pathlib import Path
import shutil

from run_cases import checksum, executable


class UnrealCases:
    def install_unreal_fixture(self, path, program, setup=""):
        path.parent.mkdir(parents=True, exist_ok=True)
        fixture = self.tests / "unreal-fixtures" / program
        executable(path, f"#!/bin/sh\nset -eu\n{setup}\nexec '{fixture}' \"$@\"\n")

    def unreal_setup(self):
        engine = Path.cwd().with_name(Path.cwd().name + "-engine")
        root = engine / "Engine"
        (root / "Build").mkdir(parents=True)
        (root / "Build/Build.version").write_text('{"MajorVersion":5,"MinorVersion":5}')
        self.install_unreal_fixture(root / "Build/BatchFiles/Linux/Build.sh", "fake-ubt")
        self.install_unreal_fixture(
            root / "Build/BatchFiles/RunUAT.sh", "fake-uat",
            "export FAKE_ARGS_LOG=\"$PWD/uat-args\"",
        )
        Path("SampleGame.uproject").write_text("{}\n")
        Path("Config").mkdir()
        Path("Config/DefaultEngine.ini").write_text("[Fixture]\nQuality=High\n")
        Path("Config/DefaultEngine.ini").chmod(0o640)
        Path("Low.ini").write_text("[Fixture]\nQuality=Low\n")
        self.commit_fixture(Path.cwd(), "SampleGame.uproject", "Config", "Low.ini", init=True)
        return engine

    def unreal_command(self):
        engine = self.unreal_setup()
        args = ("--engine", engine, "--project", "SampleGame.uproject")
        build = self.result("unreal", "ubt", *args, "--timeout", "30")
        assert build["ok"] and build["exit_code"] == 0, build
        uat = self.result("unreal", "uat", *args, "--timeout", "30")
        assert uat["ok"] and uat["exit_code"] == 0, uat

        path = str(engine / "Engine/Build/BatchFiles") + ":/usr/local/bin:/usr/bin:/bin"
        Path("uat-args").unlink()
        self.start_app(
            "unreal-runtime", "SampleGame.uproject", [], mode="unreal", adapter="unreal",
            options={"engine_version": "5.5"}, env={"PATH": path},
        )

        def runtime_args():
            return next((line for line in Path("uat-args").read_text().splitlines()
                         if "BuildCookRun" in line and "-SkipZenStore" in line
                         and "-LocalDataCachePath=" in line), None)

        # The runtime and command use separate logs so that only the runtime can satisfy this check.
        self.wait_for("the runtime's fake UAT invocation", lambda:
                      Path("uat-args").exists() and runtime_args())

    def unreal_package(self):
        engine = self.unreal_setup()
        args = ("unreal-package", "build", "--engine", engine, "--project", "SampleGame.uproject")
        package = self.result(*args, "--phase", "all")
        assert package["ok"], package
        assert [phase["status"] for phase in package["phases"]] == ["done"] * 4, package
        archive = Path(package["archive_dir"])
        manifest = Path(package["manifest"])
        assert manifest.is_file() and (archive / "SHA256SUMS").is_file()
        verified = self.result("unreal-package", "verify", archive)
        assert verified["verdict"] == "PASS", verified
        self.command("sha256sum", "-c", "SHA256SUMS", cwd=archive)

        target = Path("Config/DefaultEngine.ini")
        original = checksum(target)
        low = checksum(Path("Low.ini"))
        program = engine / "Engine/Build/BatchFiles/RunUAT.sh"
        self.install_unreal_fixture(program, "fake-uat", """
sha256sum Config/DefaultEngine.ini >> phase-hashes
for arg do
    if [ "$arg" = -cook ]; then export FAKE_MODE=nonzero; fi
done
""")
        failed = self.result(*args, "--variant", "sm5-low", "--low-config", "Low.ini", code=1)
        assert failed["phases"][1]["status"] == "failed", failed
        assert failed["swap"]["restored"] is True, failed
        assert checksum(target) == original and target.stat().st_mode & 0o777 == 0o640
        assert [line.split()[0] for line in Path("phase-hashes").read_text().splitlines()] == [low, low]

    def unreal_recovery(self):
        engine = self.unreal_setup()
        target = Path("Config/DefaultEngine.ini")
        original = checksum(target)
        low = checksum(Path("Low.ini"))
        self.install_unreal_fixture(engine / "Engine/Build/BatchFiles/RunUAT.sh", "fake-uat", """
echo $$ > uat.pid
while [ ! -e release ]; do sleep 0.1; done
""")
        args = (
            "unreal-package", "build", "--engine", engine, "--project", "SampleGame.uproject",
            "--variant", "sm5-low", "--low-config", "Low.ini", "--phase", "build",
        )
        with self.invocation(*args) as call:
            child = None
            try:
                child = self.wait_for("the fixture UAT to hold the low config",
                                      lambda: self.read_pid(Path("uat.pid")))
                assert checksum(target) == low
                self.kill_adapter_for(child)
                stdout, stderr = call.communicate(timeout=45)
                assert call.returncode != 0, (stdout, stderr)
            finally:
                Path("release").touch()
        assert checksum(target) == low
        self.result("unreal-package", "recover")
        assert checksum(target) == original and target.stat().st_mode & 0o777 == 0o640
        swaps = self.adapter_state("unreal") / "unreal/swaps"
        assert not list(swaps.glob("*.json")), list(swaps.iterdir())

    def unreal_retention(self):
        engine = self.unreal_setup()
        for _ in range(2):
            self.result(
                "unreal-package", "build", "--engine", engine, "--project", "SampleGame.uproject",
                "--phase", "all",
            )
        args = ("unreal-package", "retain")
        root = Path(".oxidepm/unreal/archives")
        plan = self.result(*args, "plan", "--archive-root", root, "--keep-last", "1")["plan"]
        candidate, = plan["candidates"]
        requested = self.result(*args, "request", plan["id"])
        approval_id = requested["approval"]["id"]
        self.approve(approval_id)
        archive = root / candidate["name"]
        (root / "KEEP").write_text(archive.name + "\n")
        stale = self.result(*args, "apply", plan["id"], "--approval", approval_id, code=3)
        assert "plan is stale" in stale["error"], stale
        assert archive.is_dir()
        assert self.json("approvals", "show", approval_id)["state"] == "approved"

    def unreal_fixture(self):
        fixture = Path("fixture.toml")
        shutil.copyfile(self.tests / "unreal-examples/fixture-sample.toml", fixture)
        self.install_unreal_fixture(Path("Game.sh"), "fake-packaged-game")
        verdict = self.result("unreal-fixture", "run", fixture)
        assert verdict["verdict"] == "PASS", verdict
        assert len(self.evidence("unreal", verdict)["rows"]) == 2, verdict

    def unreal_compare(self):
        spec = Path("compare.toml")
        shutil.copyfile(self.tests / "unreal-examples/compare-sample.toml", spec)
        for name in ("Baseline.sh", "Candidate.sh"):
            self.install_unreal_fixture(
                Path(name), "fake-packaged-game",
                "export FAKE_MARKER='FIXTURE_MARKER: PASS' FAKE_DELAY_SECONDS=0.25",
            )
        verdict = self.result("unreal-package", "compare", spec)
        assert verdict["verdict"] == "noise", verdict
        assert [row["arm"] for row in verdict["runs"]] == ["baseline", "candidate"] * 3, verdict
