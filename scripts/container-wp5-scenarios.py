"""Exercise the packaged secrets, repo, privilege-rules and relay workflows."""

from datetime import datetime, timedelta, timezone
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shlex
import socket
import sqlite3
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
from threading import Lock, Thread
import time
import tomllib
import traceback


ADAPTERS_DIR = Path(os.environ.get("OXIDEPM_PROOF_ADAPTERS", "/proof-adapters"))
SCENARIOS = (
    "off_by_default",
    "secrets",
    "secrets_limit",
    "repo_gates_bundle",
    "repo_ci",
    "privilege_rules",
    "relay",
)

SECRET_CANARY = "CANARY-WP5-SECRET-9a8b7c6d5"
SAME_USER_VALUE = "demo-same-user-value-0001"
CI_CANARY = "SYNTHETIC_WP5_CI_CANARY_9f8e7d6c"
WRONG_DIGEST = "f" * 64
PRIV_WARNING = (
    "This feature is worthless while an agent can read your sudo password or terminal, or run as you."
)

# Each scenario's commands checked against its adapter README in --selftest.
SCENARIO_COMMANDS = {
    "off_by_default": (
        "secrets/README.md",
        (
            "oxidepm secrets status",
        ),
    ),
    "secrets": (
        "secrets/README.md",
        (
            "oxidepm secrets status",
            "oxidepm secrets list",
            "oxidepm secrets policy check",
            "oxidepm secrets request",
            "oxidepm secrets use",
            "oxidepm secrets cancel",
            "oxidepm secrets rotate",
            "oxidepm secrets rotate-apply",
        ),
    ),
    "secrets_limit": (
        "secrets/docs/SECRETS.md",
        (
            "oxidepm secrets status",
            "OXIDEPM_ACTOR",
        ),
    ),
    "repo_gates_bundle": (
        "repo/README.md",
        (
            "oxidepm repo frozen",
            "oxidepm repo size",
            "oxidepm repo bundle create",
            "oxidepm repo bundle verify",
        ),
    ),
    "repo_ci": (
        "repo/README.md",
        (
            "oxidepm repo ci",
            "WRITE_TOKEN_REFUSED",
            "untrusted_remote_text",
            "alert_echo",
        ),
    ),
    "privilege_rules": (
        "privilege-rules/README.md",
        (
            "oxidepm privilege-rules add",
            "oxidepm privilege-rules proposals",
            "oxidepm privilege-rules adopt",
            "oxidepm privilege-rules request",
            "oxidepm privilege-rules check",
            "oxidepm privilege-rules attest",
            "oxidepm privilege-rules status",
            "oxidepm privilege-rules audit",
        ),
    ),
    "relay": (
        "relay/README.md",
        (
            "oxidepm relay request",
            "oxidepm relay send",
            "oxidepm relay status",
            "oxidepm relay cancel",
            "oxidepm relay outbox",
        ),
    ),
}


def expect(condition, message):
    if not condition:
        raise AssertionError(message)


def wait_for(description, check, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.08)
    raise RuntimeError(f"timed out waiting for {description}")


def utc_now():
    return datetime.now(timezone.utc)


def now_ms():
    return int(time.time() * 1000)


def sha256_hex(data):
    if isinstance(data, str):
        data = data.encode()
    return hashlib.sha256(data).hexdigest()


def write_file(path, contents, mode=None):
    path.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(contents, bytes):
        path.write_bytes(contents)
    else:
        path.write_text(contents)
    if mode is not None:
        os.chmod(path, mode)
    return path


def stop_proc(proc):
    if proc.poll() is None:
        proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def proc_alive(pid):
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    except FileNotFoundError:
        return False
    return fields[0] not in ("Z", "X")


def resolved_program(name):
    for prefix in ("/usr/bin", "/bin", "/usr/local/bin"):
        candidate = Path(prefix) / name
        if candidate.exists():
            return os.path.realpath(candidate)
    raise RuntimeError(f"could not locate system binary {name}")


def assert_no_secret_in_tree(root_dir, secret_values, *, skip_paths=()):
    skipped = {Path(p).resolve() for p in skip_paths}
    needles = [v.encode() for v in secret_values]
    for path in Path(root_dir).rglob("*"):
        if not path.is_file() or path.is_symlink():
            continue
        if path.resolve() in skipped:
            continue
        try:
            raw = path.read_bytes()
        except OSError:
            continue
        for needle in needles:
            expect(needle not in raw, f"secret value leaked into {path}")


class SandboxRefusalError(RuntimeError):
    pass


class AdapterStartError(RuntimeError):
    pass


class Fixture:
    def __init__(self, root, *, adapters_dir=ADAPTERS_DIR, allow_unenforced=False):
        self.root = Path(root).resolve()
        self.adapters_dir = Path(adapters_dir)
        self.allow_unenforced = allow_unenforced
        self.project = self.root / "project"
        self.project.mkdir()
        self.home = self.root / "state"
        self.user = self.root / "user"
        self.user.mkdir()
        self.env = dict(
            os.environ,
            HOME=str(self.user),
            OXIDEPM_HOME=str(self.home),
            XDG_CONFIG_HOME=str(self.user / ".config"),
            TMPDIR=str(self.root),
        )
        for name in (
            "OXIDEPM_SOCKET",
            "OXIDEPM_ACTOR",
            "OXIDEPM_TEST_LANDLOCK_ABI",
            "OXIDEPM_SESSION_BUS",
            "DBUS_SESSION_BUS_ADDRESS",
            "OXIDEPM_RELAY_TMUX_SOCKET",
            "TMUX",
        ):
            self.env.pop(name, None)
        self.children = []
        self.stderr = self.root / "commands.stderr"
        self.daemon_log = self.root / "daemon.stderr"
        self.captured_outputs = []

    def __enter__(self):
        return self

    def __exit__(self, *_):
        for child in reversed(self.children):
            stop_proc(child)

    def surviving_children(self):
        return sum(1 for child in self.children if proc_alive(child.pid))

    def spawn(self, logfile, *args, env=None):
        with logfile.open("ab") as log:
            proc = subprocess.Popen(
                args,
                cwd=self.project,
                env=env if env is not None else self.env,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
                start_new_session=True,
            )
        self.children.append(proc)
        return proc

    def command(self, *args, input_text=None, ok=True, cwd=None, timeout=45, extra_env=None):
        env = dict(self.env)
        if extra_env:
            for k, v in extra_env.items():
                if v is None:
                    env.pop(k, None)
                else:
                    env[k] = v
        result = subprocess.run(
            args,
            cwd=cwd or self.project,
            env=env,
            input=input_text,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
        with self.stderr.open("a") as log:
            log.write(result.stderr)
        self.captured_outputs.append((result.stdout, result.stderr))
        if ok and result.returncode:
            detail = (result.stderr or result.stdout).strip().splitlines()
            first = detail[0] if detail else f"exit {result.returncode}"
            raise RuntimeError(f"{Path(args[0]).name} exited {result.returncode}: {first}")
        return result

    def cli_raw(self, *args, cwd=None, ok=True, timeout=45, extra_env=None):
        return self.command("oxidepm", *args, cwd=cwd, ok=ok, timeout=timeout, extra_env=extra_env)

    def cli(self, *args, cwd=None, timeout=45, extra_env=None):
        return json.loads(
            self.command("oxidepm", "--json", *args, cwd=cwd, timeout=timeout, extra_env=extra_env).stdout
        )

    def cli_json_status(self, *args, cwd=None, timeout=45, extra_env=None):
        res = self.command("oxidepm", "--json", *args, cwd=cwd, ok=False, timeout=timeout, extra_env=extra_env)
        payload = json.loads(res.stdout) if res.stdout.strip() else None
        return res.returncode, payload, res.stderr

    def rpc(self, request_type, **fields):
        envelope = {
            "protocol": 2,
            "request_id": "container-wp5-proof",
            "request": {"type": request_type, **fields},
        }
        with socket.socket(socket.AF_UNIX) as conn:
            conn.settimeout(10)
            conn.connect(str(self.home / "daemon.sock"))
            conn.sendall((json.dumps(envelope) + "\n").encode())
            with conn.makefile("rb") as line:
                return json.loads(line.readline())["response"]

    def start_daemon(self):
        daemon = self.spawn(self.daemon_log, "oxidepmd")

        def ready():
            expect(daemon.poll() is None, "daemon exited during startup")
            try:
                reply = self.rpc("hello", client="container-wp5-proof")
            except (FileNotFoundError, ConnectionRefusedError):
                return False
            return reply.get("phase", {}).get("state") == "ready"

        wait_for("the daemon to become ready", ready)

    def state(self, name):
        return self.home / "adapters" / "state" / name

    def import_local(self, name, *, archive=None, digest=None):
        if archive is None:
            archive = self.adapters_dir / f"{name}.tar.gz"
            digest_file = self.adapters_dir / f"{name}.sha256"
            expect(archive.is_file() and digest_file.is_file(), f"missing local package for {name}")
            digest = digest_file.read_text().strip()
        self.command("oxidepm", "adapter", "import", str(archive), "--sha256", digest)

    def enable_imported(self, name, *, kind="service", check_yes_refused=False):
        info = self.cli("adapter", "info", name)
        fingerprint = info["fingerprint"]
        if check_yes_refused:
            yes_try = self.command("oxidepm", "adapter", "enable", name, "--yes", ok=False)
            expect(yes_try.returncode != 0, f"{name} enabled with --yes without explicit consent")
        enable_args = ["oxidepm", "adapter", "enable", name, "--accept", fingerprint]
        if self.allow_unenforced:
            enable_args.append("--allow-unenforced")
        enabled = self.command(*enable_args, ok=False)
        if enabled.returncode != 0:
            text = (enabled.stderr + "\n" + enabled.stdout).strip()
            first = next((line.strip() for line in text.splitlines() if line.strip()), "enable failed")
            if (
                "requires the sandbox to enforce" in text
                or "--allow-unenforced" in text
                or "cannot enforce" in text
                or "sandbox self-test" in text
            ):
                raise SandboxRefusalError(first)
            raise AdapterStartError(f"{name} could not be enabled: {first}")
        if kind == "service":
            def ready():
                current = self.cli("adapter", "info", name)
                return current.get("enabled") and current.get("state") == "ready"

            wait_for(f"{name} service readiness", ready)
        else:
            current = self.cli("adapter", "info", name)
            expect(current.get("enabled") is True, f"{name} tool adapter not enabled")

    def install(self, name, *, config=None, check_yes_refused=False):
        kind_file = self.adapters_dir / f"{name}.kind"
        kind = kind_file.read_text().strip() if kind_file.is_file() else "service"
        self.import_local(name)
        if config is not None:
            write_file(self.state(name) / "config.toml", config, mode=0o600)
        self.enable_imported(name, kind=kind, check_yes_refused=check_yes_refused)

    def install_patched_repo(self, *, read_paths=(), extra_hosts=()):
        """Package and enable a container-local test copy of repo with extra read/host grants."""
        manifest_src = self.adapters_dir / "repo.manifest.json"
        expect(manifest_src.is_file(), "missing repo.manifest.json in proof adapters dir")
        manifest = json.loads(manifest_src.read_text())
        fs_read = list(manifest["permissions"]["fs"]["read"])
        for p in read_paths:
            canon = os.path.realpath(p)
            if canon not in fs_read:
                fs_read.append(canon)
        manifest["permissions"]["fs"]["read"] = fs_read
        if extra_hosts:
            hosts = list(manifest["permissions"]["network"].get("hosts", []))
            for host in extra_hosts:
                if host not in hosts:
                    hosts.append(host)
            manifest["permissions"]["network"]["hosts"] = hosts

        stage = self.root / "patched-repo-pkg"
        stage.mkdir(exist_ok=True)
        manifest_path = write_file(stage / "manifest.json", json.dumps(manifest, indent=2) + "\n", mode=0o644)
        exe_name = manifest["exec"]
        exe_src = Path("/usr/local/bin") / exe_name
        expect(exe_src.is_file(), f"missing {exe_src}")
        archive = self.root / "repo-patched.tar.gz"
        with tarfile.open(archive, "w:gz", format=tarfile.GNU_FORMAT) as tar:
            tar.add(manifest_path, arcname="manifest.json")
            tar.add(exe_src, arcname=exe_name)
        digest = sha256_hex(archive.read_bytes())
        self.import_local("repo", archive=archive, digest=digest)
        self.enable_imported("repo", kind="service", check_yes_refused=True)

    def decide_approval(self, approval_id, action="approve"):
        cmd = ("script", "-qec", shlex.join(("oxidepm", "approvals", action, approval_id)), "/dev/null")
        self.command(*cmd, input_text=f"{action}\n")

    def approve(self, approval_id):
        self.decide_approval(approval_id, "approve")


def git_run(repo_dir, *args, extra_env=None):
    env = {
        "PATH": "/usr/bin:/bin:/usr/local/bin",
        "HOME": str(Path(repo_dir).parent),
        "GIT_AUTHOR_NAME": "Fixture Author",
        "GIT_AUTHOR_EMAIL": "fixture@example.test",
        "GIT_COMMITTER_NAME": "Fixture Author",
        "GIT_COMMITTER_EMAIL": "fixture@example.test",
        "GIT_AUTHOR_DATE": "2026-06-15T12:00:00Z",
        "GIT_COMMITTER_DATE": "2026-06-15T12:00:00Z",
    }
    if extra_env:
        env.update(extra_env)
    res = subprocess.run(
        ("git", *args),
        cwd=repo_dir,
        env=env,
        text=True,
        capture_output=True,
        timeout=30,
    )
    if res.returncode != 0:
        raise RuntimeError(f"git {args} failed ({res.returncode}): {res.stderr.strip()}")
    return res.stdout


def init_git_repo(repo_dir):
    repo_dir.mkdir(parents=True, exist_ok=True)
    git_run(repo_dir, "init", "-q", "-b", "main")
    write_file(repo_dir / "README.md", "fixture repository\n")
    git_run(repo_dir, "add", ".")
    git_run(repo_dir, "commit", "-q", "-m", "initial commit")


def commit_git_file(repo_dir, rel_path, content, message="update", extra_env=None):
    write_file(repo_dir / rel_path, content)
    git_run(repo_dir, "add", rel_path)
    git_run(repo_dir, "commit", "-q", "-m", message, extra_env=extra_env)


class FakeCIServer:
    """Loopback GitHub-style CI stand-in running inside the container."""

    def __init__(self, handler_fn):
        self._lock = Lock()
        self._handler_fn = handler_fn
        self.calls = []
        self._server = None
        self._thread = None

    def set_handler(self, handler_fn):
        with self._lock:
            self._handler_fn = handler_fn

    def reset_calls(self):
        with self._lock:
            self.calls.clear()

    def call_paths(self):
        with self._lock:
            return list(self.calls)

    def base_url(self):
        return f"http://127.0.0.1:{self._server.server_port}"

    def __enter__(self):
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                with outer._lock:
                    outer.calls.append(self.path)
                    fn = outer._handler_fn
                status, headers, body = fn(self.path, self.headers)
                if isinstance(body, str):
                    body_bytes = body.encode()
                else:
                    body_bytes = body
                self.send_response(status)
                for k, v in headers:
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(body_bytes)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body_bytes)

            def log_message(self, *_):
                pass

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, *_):
        self._server.shutdown()
        self._thread.join(timeout=10)
        self._server.server_close()


def off_by_default(f):
    """All four WP5 adapters start disabled, require consent, and disclose their limits."""
    broad_adapters = {"secrets", "repo", "relay"}
    adapters = ("secrets", "repo", "privilege-rules", "relay")
    for name in adapters:
        f.import_local(name)
        info = f.cli("adapter", "info", name)
        expect(info.get("enabled") is False, f"{name} unexpectedly enabled on import")
        if name in broad_adapters:
            yes_try = f.cli_raw("adapter", "enable", name, "--yes", ok=False)
            expect(yes_try.returncode != 0, f"{name} enabled with --yes without --accept")
        else:
            bare_try = f.cli_raw("adapter", "enable", name, ok=False)
            expect(bare_try.returncode != 0, f"{name} enabled without explicit consent")
        still = f.cli("adapter", "info", name)
        expect(still.get("enabled") is False, f"{name} became enabled after refused enable")

    # Commands fail while adapters are disabled.
    for argv in (
        ("secrets", "status"),
        ("repo", "size", "example"),
        ("privilege-rules", "status"),
        ("relay", "status"),
    ):
        rc, _, _ = f.cli_json_status(*argv)
        expect(rc != 0, f"{argv} succeeded while adapter was disabled")

    # Verify manifest disclosures surface in `adapter info`.
    secrets_info = f.cli_raw("adapter", "info", "secrets").stdout.lower()
    expect("same user" in secrets_info, "secrets info missing same-user warning")
    repo_info = f.cli_raw("adapter", "info", "repo").stdout.lower()
    expect("api.github.com" in repo_info, "repo info missing outbound host api.github.com")
    expect(
        "not enforced per host" in repo_info or "cannot enforce destination hosts" in repo_info,
        "repo info missing outbound host kernel boundary disclosure",
    )
    priv_info = f.cli_raw("adapter", "info", "privilege-rules").stdout
    expect(PRIV_WARNING in priv_info, "privilege-rules info missing same-user warning")
    relay_info = f.cli_raw("adapter", "info", "relay").stdout
    expect("OXIDEPM_RELAY_TMUX_SOCKET" in relay_info, "relay info missing socket env disclosure")


def secrets(f):
    """secrets: policy check, Mode A approval, confined stdin exec, redaction, rotation, AI refusal."""
    f.install("secrets", check_yes_refused=True)
    state = Path(os.path.realpath(f.state("secrets")))
    env_path = state / "values.env"
    env_template = (
        "# Header comment kept verbatim\n\n"
        "OTHER=\"quoted value\"\n"
        "TOKEN={value}\n"
        "export EXTRA=keep-me # inline\n"
    )
    write_file(env_path, env_template.format(value=SECRET_CANARY), mode=0o600)

    bash_bin = resolved_program("bash")
    script = (
        f'IFS= read -r -d "" v; '
        f'if read -r _ < "{env_path}" 2>/dev/null; then echo "LEAK_READ_ENV"; exit 9; fi; '
        f'echo "len=${{#v}} seen=$v"; '
        f'echo "err=$v" >&2; '
        f'echo "path=$PATH lang=$LANG"'
    )
    policy_toml = (
        f'[secret.Demo]\n'
        f'backend = "envfile"\n'
        f'key = "{env_path}#TOKEN"\n'
        f'purpose = "Run confined command"\n'
        f'apps = ["sample-app"]\n'
        f'exec = {json.dumps([bash_bin, "-c", script])}\n'
        f'dependants = ["ci-runner", "staging-worker"]\n'
        f'rotate_length = 32\n'
        f'ttl_secs = 90\n'
        f'max_uses = 2\n'
        f'min_length = 8\n'
    )
    write_file(state / "policy.toml", policy_toml, mode=0o600)

    checked = f.cli("secrets", "policy", "check")["result"]
    expect(checked.get("entries") == 1, f"unexpected policy check result: {checked}")
    listed = f.cli("secrets", "list")["result"]
    expect(len(listed.get("secrets", [])) == 1, f"unexpected secrets list: {listed}")
    status = f.cli("secrets", "status")["result"]
    expect(status.get("entries") == 1, f"unexpected secrets status: {status}")

    # Mode A human-only approval flow for --run.
    requested = f.cli("secrets", "request", "Demo", "--purpose", "Run confined command", "--run")["result"]
    run_id = requested["requests"][0]["id"]

    # Unapproved use is refused.
    rc, _, _ = f.cli_json_status("secrets", "use", run_id)
    expect(rc != 0, "unapproved secrets use succeeded")

    # Approval inspection does not expose the secret or exec argv.
    shown = f.cli_raw("approvals", "show", run_id).stdout
    expect(SECRET_CANARY not in shown, "secret leaked into approvals show")
    expect("LEAK_READ_ENV" not in shown, "exec script leaked into approvals show")

    # Approve via terminal PTY and run confined command.
    f.approve(run_id)
    used_plain = f.cli_raw("secrets", "use", run_id, ok=False)
    expect(
        used_plain.returncode == 0,
        f"secrets use failed (rc={used_plain.returncode}): stdout={used_plain.stdout!r} stderr={used_plain.stderr!r}",
    )
    expect(f"len={len(SECRET_CANARY)} seen=<redacted>" in used_plain.stdout, f"unexpected stdout: {used_plain.stdout!r}")
    expect("err=<redacted>" in used_plain.stderr, f"unexpected stderr: {used_plain.stderr!r}")
    expect("path=/usr/bin:/bin lang=C" in used_plain.stdout, f"unexpected confined env: {used_plain.stdout!r}")
    expect("LEAK_READ_ENV" not in used_plain.stdout, "confined command could read values.env")
    expect(SECRET_CANARY not in used_plain.stdout and SECRET_CANARY not in used_plain.stderr, "secret leaked in use output")

    # Reusing the same approval fails.
    rc, _, _ = f.cli_json_status("secrets", "use", run_id)
    expect(rc != 0, "spent secrets approval was reused")

    # Cancel flow on a pending request.
    cancel_req = f.cli("secrets", "request", "Demo", "--purpose", "Run confined command", "--run")["result"]
    cancel_id = cancel_req["requests"][0]["id"]
    f.cli("secrets", "cancel", cancel_id)

    # Rotation flow: dry-run checklist, then real rotate + terminal approve + rotate-apply.
    dry_rot = f.cli("--dry-run", "secrets", "rotate", "Demo")["result"]
    expect(dry_rot.get("dry_run") is True, f"rotate --dry-run flag wrong: {dry_rot}")
    expect(dry_rot["checklist"][:2] == ["ci-runner", "staging-worker"], f"unexpected checklist: {dry_rot}")

    rot_req = f.cli("secrets", "rotate", "Demo")["result"]
    rot_id = rot_req["id"]
    rc, unapproved_rot, _ = f.cli_json_status("secrets", "rotate-apply", rot_id)
    expect(rc != 0 and unapproved_rot["result"]["code"] == "not_approved", f"expected not_approved: {unapproved_rot}")

    f.approve(rot_id)
    applied = f.cli("secrets", "rotate-apply", rot_id)["result"]
    expect(applied.get("state") == "rotated" and applied.get("generation") == 1, f"unexpected rotate-apply: {applied}")
    expect((os.stat(env_path).st_mode & 0o7777) == 0o600, "values.env permissions drifted after rotation")

    env_text = env_path.read_text()
    new_token = next(line.removeprefix("TOKEN=") for line in env_text.splitlines() if line.startswith("TOKEN="))
    expect(len(new_token) == 32 and new_token.isalnum() and new_token.isascii(), f"unexpected rotated token format")
    expect(new_token != SECRET_CANARY, "rotated token matched old value")
    expect(env_text == env_template.format(value=new_token), "rotation altered unrelated lines in values.env")

    rot_path = state / "rotations.json"
    expect((os.stat(rot_path).st_mode & 0o7777) == 0o600, "rotations.json not mode 0600")
    rot_doc = json.loads(rot_path.read_text())
    rec = rot_doc["secrets"]["Demo"]
    expect(rec["generation"] == 1, f"unexpected generation in rotations.json: {rec}")
    marker = rec["marker"]
    prev_marker = rec["previous_marker"]
    expect(len(marker) == 16 and len(prev_marker) == 16 and marker != prev_marker, "invalid rotation markers")

    status_after = f.cli("secrets", "status")["result"]
    expect(status_after["rotations"][0]["generation"] == 1, f"status missing rotation generation: {status_after}")
    status_blob = json.dumps(status_after)
    expect(marker not in status_blob and prev_marker not in status_blob, "rotation markers leaked into status")
    expect("salt" not in status_blob, "rotation salt leaked into status")

    # AI actor refused across all secrets verbs.
    ai_env = {"OXIDEPM_ACTOR": "ai:demo"}
    for argv in (
        ("secrets", "status"),
        ("secrets", "list"),
        ("secrets", "policy", "check"),
        ("secrets", "request", "Demo", "--purpose", "Run confined command", "--run"),
        ("secrets", "use", run_id),
        ("secrets", "cancel", cancel_id),
        ("secrets", "rotate", "Demo"),
        ("secrets", "rotate-apply", rot_id),
    ):
        rc, _, _ = f.cli_json_status(*argv, extra_env=ai_env)
        expect(rc != 0, f"AI actor was allowed to run {argv}")

    # Zero secret leaks in any captured output or state/audit file outside values.env.
    for out, err in f.captured_outputs:
        for secret_val in (SECRET_CANARY, new_token):
            expect(secret_val not in out and secret_val not in err, "secret value leaked into CLI output")
    assert_no_secret_in_tree(f.home, (SECRET_CANARY, new_token), skip_paths=(env_path,))


def secrets_limit(f):
    """Container demonstration of the same-user boundary: no OXIDEPM_ACTOR bypasses policy; ai:demo is refused."""
    f.install("secrets")
    state = Path(os.path.realpath(f.state("secrets")))
    env_path = state / "values.env"
    policy_path = state / "policy.toml"
    true_bin = resolved_program("true")

    def make_policy(purpose):
        return (
            f'[secret.Demo]\n'
            f'backend = "envfile"\n'
            f'key = "{env_path}#TOKEN"\n'
            f'purpose = "{purpose}"\n'
            f'apps = ["demo-app"]\n'
            f'exec = {json.dumps([true_bin])}\n'
            f'ttl_secs = 90\n'
        )

    write_file(env_path, f"TOKEN={SAME_USER_VALUE}\n", mode=0o600)
    write_file(policy_path, make_policy("Read demo metadata"), mode=0o600)

    approvals_before = f.rpc("approval.list")["approvals"]
    expect(approvals_before == [], f"expected empty inbox before demo: {approvals_before}")

    edited_policy = make_policy("Edited by same-user process")
    expected_digest = sha256_hex(edited_policy)
    bash_bin = resolved_program("bash")
    demo_script = (
        'set -eu; '
        'val=$(cat "$1"); '
        'echo "envfile_read=$val"; '
        'printf "%s" "$3" > "$2"; '
        'chmod 0600 "$2"; '
        'oxidepm --json secrets status'
    )
    proc = f.command(
        bash_bin, "-c", demo_script, "same-user-demo",
        str(env_path), str(policy_path), edited_policy,
        extra_env={"OXIDEPM_ACTOR": None},
    )
    lines = proc.stdout.splitlines()
    expect(lines[0] == f"envfile_read=TOKEN={SAME_USER_VALUE}", f"same-user read failed: {proc.stdout!r}")
    status_json = json.loads("\n".join(lines[1:]))
    expect(status_json["result"]["entries"] == 1, f"unexpected status entries: {status_json}")
    expect(status_json["result"]["policy_sha256"] == expected_digest, "edited policy digest did not take effect")
    expect(f.rpc("approval.list")["approvals"] == [], "same-user limit demo unexpectedly created approvals")

    # Same-user process declaring OXIDEPM_ACTOR=ai:demo is refused across all verbs.
    ai_env = {"OXIDEPM_ACTOR": "ai:demo"}
    for argv in (
        ("secrets", "status"),
        ("secrets", "list"),
        ("secrets", "policy", "check"),
        ("secrets", "request", "Demo", "--purpose", "Edited by same-user process", "--run"),
        ("secrets", "use", "apr_00000000000000000000000000000001"),
        ("secrets", "cancel", "apr_00000000000000000000000000000001"),
        ("secrets", "rotate", "Demo"),
        ("secrets", "rotate-apply", "apr_00000000000000000000000000000001"),
    ):
        rc, _, _ = f.cli_json_status(*argv, extra_env=ai_env)
        expect(rc != 0, f"OXIDEPM_ACTOR=ai:demo was allowed to run {argv}")


def repo_gates_bundle(f):
    """repo: frozen/size report-only verdicts and bundle create/verify (happy + refusal codes)."""
    repos_root = f.root / "git-fixtures"
    src_repo = repos_root / "src"
    dst_repo = repos_root / "dst"
    empty_repo = repos_root / "empty.git"

    init_git_repo(src_repo)
    git_run(repos_root, "clone", "-q", str(src_repo), str(dst_repo))
    empty_repo.mkdir(parents=True)
    git_run(empty_repo, "init", "-q", "--bare")

    # Clean commit on src_repo for bundle hand-off.
    commit_git_file(src_repo, "src/app.rs", "pub fn ok() {}\n", "clean app commit")

    f.install_patched_repo(read_paths=(src_repo, dst_repo, empty_repo))
    state = Path(os.path.realpath(f.state("repo")))
    handoff = state / "handoff"
    handoff.mkdir(mode=0o700, exist_ok=True)
    os.chmod(handoff, 0o700)

    def write_repo_toml(repo_path, *, author_allow=("fixture@example.test",), extra=""):
        toml_text = (
            f'[[repo]]\n'
            f'name = "example"\n'
            f'path = {json.dumps(os.path.realpath(repo_path))}\n'
            f'base = "HEAD^"\n'
            f'frozen = ["LICENSE", "schema/**"]\n'
            f'ceilings = [{{ glob = "src/**", max_lines = 2 }}]\n'
            f'total_max_lines = 4\n'
            f'author_allow = {json.dumps(list(author_allow))}\n'
            f'{extra}\n'
            f'[handoff]\n'
            f'dir = {json.dumps(str(handoff))}\n'
        )
        write_file(state / "repo.toml", toml_text, mode=0o600)

    # 1. Create bundle from clean commit and verify against receiver clone.
    write_repo_toml(src_repo)
    rc, created_env, stderr = f.cli_json_status(
        "repo", "bundle", "create", "example", "--range", "HEAD^..main", "--out", "change.bundle"
    )
    expect(rc == 0, f"bundle create failed ({rc}): {stderr}")
    created = created_env["result"]
    expect(created.get("code") == "OK" and created.get("commits") == 1, f"unexpected bundle create: {created}")
    bundle_file = handoff / "change.bundle"
    expect(bundle_file.is_file() and (handoff / "change.bundle.sha256").is_file(), "bundle or sha256 sidecar missing")

    write_repo_toml(dst_repo)
    rc, verified_env, stderr = f.cli_json_status("repo", "bundle", "verify", "example", "change.bundle")
    expect(rc == 0, f"bundle verify failed ({rc}): {stderr}")
    expect(verified_env["result"].get("code") == "OK", f"unexpected bundle verify: {verified_env}")
    audit_notes = list((state / "bundle-audit").iterdir())
    expect(len(audit_notes) >= 2, "missing bundle-audit receipts")
    expect(all((os.stat(p).st_mode & 0o777) == 0o600 for p in audit_notes), "bundle-audit receipt mode != 0600")

    # 2. Tampered bundle -> BAD_DIGEST (exit 1).
    good_bytes = bundle_file.read_bytes()
    tampered = bytearray(good_bytes)
    tampered[-1] ^= 1
    bundle_file.write_bytes(bytes(tampered))
    rc, bad_digest, _ = f.cli_json_status("repo", "bundle", "verify", "example", "change.bundle")
    expect(rc == 1 and bad_digest["result"]["code"] == "BAD_DIGEST", f"expected BAD_DIGEST: rc={rc} {bad_digest}")
    bundle_file.write_bytes(good_bytes)

    # 3. Missing prerequisite commits -> BAD_ANCESTRY (exit 1).
    write_repo_toml(empty_repo)
    rc, bad_anc, _ = f.cli_json_status("repo", "bundle", "verify", "example", "change.bundle")
    expect(rc == 1 and bad_anc["result"]["code"] == "BAD_ANCESTRY", f"expected BAD_ANCESTRY: rc={rc} {bad_anc}")

    # 4. Disallowed author -> BAD_AUTHOR (exit 1).
    write_repo_toml(dst_repo, author_allow=("someone-else@example.test",))
    rc, bad_auth, _ = f.cli_json_status("repo", "bundle", "verify", "example", "change.bundle")
    expect(rc == 1 and bad_auth["result"]["code"] == "BAD_AUTHOR", f"expected BAD_AUTHOR: rc={rc} {bad_auth}")

    # 5. Report-only frozen & size gates (exit 0 even when ok=false; exit 2 on error).
    commit_git_file(src_repo, "schema/v1.json", "{\"v\":1}\n", "touch frozen schema")
    commit_git_file(src_repo, "src/big.rs", "a\nb\nc\nd\n", "exceed size ceiling")
    write_repo_toml(src_repo)

    rc, frozen_env, stderr = f.cli_json_status("repo", "frozen", "example", "--range", "HEAD~2..HEAD", "--json")
    expect(rc == 0, f"repo frozen exited {rc} instead of 0: {stderr}")
    frozen_res = frozen_env["result"]
    expect(frozen_res["ok"] is False, f"expected frozen violation: {frozen_res}")
    expect(
        any(v.get("path") == "schema/v1.json" for v in frozen_res.get("violations", [])),
        f"schema/v1.json violation missing: {frozen_res}",
    )

    rc, size_env, stderr = f.cli_json_status("repo", "size", "example", "--json")
    expect(rc == 0, f"repo size exited {rc} instead of 0: {stderr}")
    size_res = size_env["result"]
    expect(size_res["ok"] is False and size_res["total_over"] is True, f"expected size violation: {size_res}")

    rc, _, _ = f.cli_json_status("repo", "size", "unknown-repo")
    expect(rc == 2, f"expected exit 2 for unknown repo, got {rc}")


def repo_ci(f):
    """repo ci: loopback fake CI happy path, write-scope refusal, host/redirect refusal, zero leak, AI refusal."""
    git_dir = f.root / "ci-repo"
    init_git_repo(git_dir)

    log_body = (
        "2026-12-06T10:00:00Z INFO compiling crate\n"
        "test ok_one ... ok\n"
        "\x1b[31mFAILED\x1b[0m test_alpha \u202ebidi\x07 bell\n"
        f"error[E0308]: mismatched types {'x' * 160}\n"
        f"thread 'main' panicked at src/lib.rs:42: {CI_CANARY}\n"
        "AssertionError: expected 1 got 2\n"
        "--- FAIL: TestBeta (0.01s)\n"
        "test result: FAILED. 1 passed; 4 failed\n"
    )

    def happy_handler(path, _headers):
        if path == "/repos/acme/widget":
            return (
                200,
                [
                    ("Content-Type", "application/json"),
                    ("X-OAuth-Scopes", "actions:read, metadata:read"),
                ],
                json.dumps({
                    "full_name": "acme/widget",
                    "permissions": {"pull": True, "push": False, "admin": False, "maintain": False},
                }),
            )
        if path.startswith("/repos/acme/widget/actions/runs?branch=main"):
            return (
                200,
                [("Content-Type", "application/json")],
                json.dumps({
                    "workflow_runs": [{
                        "id": 9001,
                        "status": "completed",
                        "conclusion": "failure",
                        "head_branch": "main",
                    }]
                }),
            )
        if path == "/repos/acme/widget/actions/runs/9001/jobs?per_page=50":
            return (
                200,
                [("Content-Type", "application/json")],
                json.dumps({
                    "jobs": [
                        {"id": 501, "name": "lint", "status": "completed", "conclusion": "success", "steps": []},
                        {
                            "id": 502,
                            "name": f"unit-tests {CI_CANARY}",
                            "status": "completed",
                            "conclusion": "failure",
                            "steps": [
                                {"name": "Checkout", "conclusion": "success"},
                                {"name": "Run cargo test", "conclusion": "failure"},
                            ],
                        },
                    ]
                }),
            )
        if path == "/repos/acme/widget/actions/jobs/502/logs":
            return (200, [("Content-Type", "text/plain; charset=utf-8")], log_body)
        return (404, [("Content-Type", "text/plain")], f"unexpected {path}")

    with FakeCIServer(happy_handler) as primary, FakeCIServer(
        lambda _p, _h: (200, [("Content-Type", "text/plain")], "FAILED redirected")
    ) as redirect_target:
        f.install_patched_repo(read_paths=(git_dir,), extra_hosts=("127.0.0.1",))
        state = Path(os.path.realpath(f.state("repo")))
        token_path = write_file(state / "tokens" / "ci.token", f"{CI_CANARY}\n", mode=0o600)

        def write_ci_config(*, allowed_hosts=("127.0.0.1",), extra=""):
            toml_text = (
                f'[[repo]]\n'
                f'name = "example"\n'
                f'path = {json.dumps(os.path.realpath(git_dir))}\n\n'
                f'[repo.ci]\n'
                f'provider = "github"\n'
                f'base_url = {json.dumps(primary.base_url())}\n'
                f'allowed_hosts = {json.dumps(list(allowed_hosts))}\n'
                f'repository = "acme/widget"\n'
                f'token_file = "tokens/ci.token"\n'
                f'{extra}\n'
            )
            write_file(state / "repo.toml", toml_text, mode=0o600)

        # (a) Happy failing-line extraction + scrubbing + truncation + zero token leak.
        write_ci_config(extra="max_failure_lines = 4\nmax_line_bytes = 80")
        rc, happy_env, stderr = f.cli_json_status("repo", "ci", "example", "--branch", "main", "--json")
        expect(rc == 0, f"repo ci happy path failed ({rc}): {stderr}")
        res = happy_env["result"]
        expect(res["schema"] == 1, f"unexpected schema: {res}")
        expect(res["untrusted_remote_text"] is True, f"untrusted_remote_text not true: {res}")
        expect(res["alert_echo"] is False, f"alert_echo not false: {res}")
        expect(res["conclusion"] == "failure" and res["run_id"] == 9001, f"unexpected run info: {res}")
        expect(res["truncated"] is True, f"expected truncated=true: {res}")
        failures = res["failures"]
        expect(len(failures) == 4, f"expected 4 capped failure lines: {failures}")
        for line in failures:
            expect(len(line.encode()) <= 80, f"line exceeded max_line_bytes: {line!r}")
            expect("\x1b" not in line and "[31m" not in line, f"ANSI remained: {line!r}")
            expect("\u202e" not in line and "\x07" not in line, f"control char remained: {line!r}")
            expect(CI_CANARY not in line, f"canary leaked in failure line: {line!r}")
        joined = "\n".join(failures)
        expect("FAILED" in joined and "Run cargo test" in joined, f"missing expected failure content: {joined}")

        # (b) Write-scoped token probe refusal (header + push permission).
        primary.reset_calls()
        primary.set_handler(lambda path, _h: (
            200,
            [("Content-Type", "application/json"), ("X-OAuth-Scopes", "repo")],
            json.dumps({"permissions": {"pull": True, "push": False, "admin": False, "maintain": False}}),
        ) if path == "/repos/acme/widget" else (200, [("Content-Type", "application/json")], "{}"))
        rc, write_ref, _ = f.cli_json_status("repo", "ci", "example", "--branch", "main", "--json")
        expect(rc == 2 and write_ref["result"]["code"] == "WRITE_TOKEN_REFUSED", f"expected WRITE_TOKEN_REFUSED: {write_ref}")
        expect(primary.call_paths() == ["/repos/acme/widget"], f"polled beyond probe: {primary.call_paths()}")

        primary.reset_calls()
        primary.set_handler(lambda path, _h: (
            200,
            [("Content-Type", "application/json")],
            json.dumps({"permissions": {"pull": True, "push": True, "admin": False, "maintain": False}}),
        ) if path == "/repos/acme/widget" else (200, [("Content-Type", "application/json")], "{}"))
        rc, push_ref, _ = f.cli_json_status("repo", "ci", "example", "--branch", "main", "--json")
        expect(rc == 2 and push_ref["result"]["code"] == "WRITE_TOKEN_REFUSED", f"expected WRITE_TOKEN_REFUSED on push: {push_ref}")
        expect(primary.call_paths() == ["/repos/acme/widget"], f"polled beyond push probe: {primary.call_paths()}")

        # (c) Unlisted host refused before connecting.
        primary.reset_calls()
        write_ci_config(allowed_hosts=("api.github.com",))
        rc, host_ref, _ = f.cli_json_status("repo", "ci", "example", "--branch", "main", "--json")
        expect(rc == 2 and host_ref["result"]["code"] == "host_not_allowed", f"expected host_not_allowed: {host_ref}")
        expect(primary.call_paths() == [], f"connected to disallowed host: {primary.call_paths()}")

        # (d) 302 redirect refused and target receives zero hits.
        write_ci_config(allowed_hosts=("127.0.0.1",))
        primary.set_handler(lambda path, _h: (
            200,
            [("Content-Type", "application/json")],
            json.dumps({"permissions": {"pull": True, "push": False, "admin": False, "maintain": False}}),
        ) if path == "/repos/acme/widget" else (
            302,
            [("Location", f"{redirect_target.base_url()}/secret-log")],
            "moved",
        ))
        rc, redir_ref, _ = f.cli_json_status("repo", "ci", "example", "--branch", "main", "--json")
        expect(rc == 2 and redir_ref["result"]["code"] == "redirect_refused", f"expected redirect_refused: {redir_ref}")
        expect(redirect_target.call_paths() == [], f"followed 302 redirect: {redirect_target.call_paths()}")

        # (e) AI actor refused before any network call.
        primary.reset_calls()
        primary.set_handler(happy_handler)
        rc, _, _ = f.cli_json_status(
            "repo", "ci", "example", "--branch", "main", "--json", extra_env={"OXIDEPM_ACTOR": "ai:demo"}
        )
        expect(rc != 0, "AI actor was allowed to run repo ci")
        expect(primary.call_paths() == [], f"AI actor triggered CI network call: {primary.call_paths()}")

        # Zero canary token leak in CLI outputs, daemon logs, or audit log.
        for out, err in f.captured_outputs:
            expect(CI_CANARY not in out and CI_CANARY not in err, "CI canary leaked into CLI output")
        assert_no_secret_in_tree(f.home, (CI_CANARY,), skip_paths=(token_path,))


def privilege_rules(f):
    """privilege-rules: add/list/deny-list refusal, generate, approve+check, install block, attest/audit, AI refusal."""
    f.install("privilege-rules")
    state = Path(os.path.realpath(f.state("privilege-rules")))
    write_file(
        state / "commands.json",
        json.dumps({
            "grantee": "operator",
            "commands": [
                {"id": "REPORT", "program": "/opt/fixture/report", "args": ["status"], "run_as": "root"},
            ],
        }),
        mode=0o600,
    )

    # Wait for startup audit to finish.
    def startup_audited():
        rc, payload, _ = f.cli_json_status("privilege-rules", "status")
        return rc == 0 and isinstance(payload["result"].get("last_audit"), str)

    wait_for("privilege-rules startup audit", startup_audited)

    # Built-in deny-list refuses shell, interpreter, and wildcard arguments via proposals/adopt.
    proposals = state / "proposals"
    proposals.mkdir(mode=0o700, exist_ok=True)
    denied_cases = (
        ("deny-shell", {"program": "/bin/sh", "args": ["-c", "id"], "runas": "root", "reason": "bad shell", "ttl_hours": 24}),
        ("deny-interp", {"program": "/usr/bin/python3", "args": ["script.py"], "runas": "root", "reason": "bad interp", "ttl_hours": 24}),
        ("deny-wild", {"program": "/opt/fixture/report", "args": ["*"], "runas": "root", "reason": "wildcard arg", "ttl_hours": 24}),
    )
    for name, payload in denied_cases:
        write_file(proposals / f"{name}.json", json.dumps(payload), mode=0o600)
    listed_props = f.cli("privilege-rules", "proposals")["result"]
    expect(len(listed_props.get("proposals", [])) == 3, f"expected 3 proposals: {listed_props}")
    for name, _ in denied_cases:
        rc, _, _ = f.cli_json_status("privilege-rules", "adopt", name, "--tag", "denied")
        expect(rc != 0, f"denied proposal {name} was unexpectedly adopted")

    # Add valid rule expiring in 2 days (within default 3-day expiring_soon window).
    expires = (utc_now() + timedelta(days=2)).strftime("%Y-%m-%dT%H:%M:%SZ")
    f.cli(
        "privilege-rules", "add", "REPORT",
        "--tag", "daily", "--reason", "Container proof rule", "--expires", expires,
    )
    listed = f.cli("privilege-rules", "list")["result"]
    expect(len(listed.get("rules", [])) == 1, f"unexpected privilege-rules list: {listed}")

    generated = f.cli("privilege-rules", "generate")["result"]
    draft_path = Path(generated["path"])
    if not draft_path.is_absolute():
        draft_path = state / draft_path
    expect(draft_path.is_file() and (os.stat(draft_path).st_mode & 0o777) == 0o600, f"draft missing or not 0600: {draft_path}")
    expect(generated["sha256"] == sha256_hex(draft_path.read_bytes()), "generated sha256 mismatch")

    # Request + unapproved refusal + terminal approve + check (built-in validator, spawn=none).
    req = f.cli("privilege-rules", "request", "--purpose", "Install proof rule")["result"]
    req_id = req["id"]
    rc, unapproved, _ = f.cli_json_status("privilege-rules", "check", req_id)
    expect(rc != 0 and unapproved["result"]["code"] == "approval_required", f"expected approval_required: {unapproved}")

    f.approve(req_id)
    checked_plain = f.cli_raw("privilege-rules", "check", req_id)
    expect(checked_plain.returncode == 0, f"privilege-rules check failed: {checked_plain.stderr}")
    expect("sudo visudo -cf '" in checked_plain.stdout, f"missing manual visudo install instructions: {checked_plain.stdout!r}")
    expect(generated["sha256"] in checked_plain.stdout, f"checked output missing draft digest: {checked_plain.stdout!r}")

    # Verify structured JSON validation result on a second approved request.
    req2 = f.cli("privilege-rules", "request", "--purpose", "Verify checked JSON")["result"]
    f.approve(req2["id"])
    checked_doc = f.cli("privilege-rules", "check", req2["id"])["result"]
    expect(checked_doc.get("validation") == "checked", f"unexpected check json: {checked_doc}")
    checked_digest = checked_doc["sha256"]
    expect(checked_digest == generated["sha256"], "checked digest mismatch")

    # Attest with mismatched digest -> verify rate limit first, then backdate last_audit to exercise live audit.
    f.cli("privilege-rules", "attest", WRONG_DIGEST, "--note", "wrong-digest-proof")
    limited = f.cli("privilege-rules", "audit")["result"]
    expect(limited.get("rate_limited") is True, f"expected immediate manual audit rate limit: {limited}")

    def backdate_last_audit():
        audit_file = state / "audit.json"
        doc = json.loads(audit_file.read_text())
        doc["last_audit"] = (utc_now() - timedelta(minutes=15)).strftime("%Y-%m-%dT%H:%M:%SZ")
        write_file(audit_file, json.dumps(doc), mode=0o600)

    backdate_last_audit()
    drift_audit = f.cli("privilege-rules", "audit", "--json")["result"]
    kinds = {item["kind"] for item in drift_audit.get("items", [])}
    expect("drift" in kinds, f"expected drift item after wrong attestation: {drift_audit}")
    expect("expiring_soon" in kinds, f"expected expiring_soon item for 2-day rule: {drift_audit}")

    # Attest with matching digest -> drift resolves.
    f.cli("privilege-rules", "attest", checked_digest, "--note", "matching-digest-proof")
    backdate_last_audit()
    clean_audit = f.cli("privilege-rules", "audit", "--json")["result"]
    clean_kinds = {item["kind"] for item in clean_audit.get("items", [])}
    expect("drift" not in clean_kinds, f"drift did not clear after matching attestation: {clean_audit}")
    expect(
        any(c.get("transition") == "resolved" and c.get("kind") == "drift" for c in clean_audit.get("changes", [])),
        f"missing resolved drift transition: {clean_audit}",
    )

    # AI actor refused across privilege-rules verbs.
    ai_env = {"OXIDEPM_ACTOR": "ai:demo"}
    for argv in (
        ("privilege-rules", "status"),
        ("privilege-rules", "list"),
        ("privilege-rules", "generate"),
        ("privilege-rules", "request"),
        ("privilege-rules", "check", req_id),
        ("privilege-rules", "attest", checked_digest),
        ("privilege-rules", "audit"),
    ):
        rc, _, _ = f.cli_json_status(*argv, extra_env=ai_env)
        expect(rc != 0, f"AI actor was allowed to run {argv}")


def relay(f):
    """relay: real throwaway tmux server, paste-only bracketed delivery, sanitization, expiry/AI refusals."""
    tmux_dir = f.root / "tmux-runtime"
    tmux_dir.mkdir(mode=0o700)
    tmux_sock = tmux_dir / "tmux.sock"
    capture_path = tmux_dir / "received.bin"
    tmux_log = f.root / "tmux.stderr"

    tmux_server = f.spawn(tmux_log, "tmux", "-f", "/dev/null", "-S", str(tmux_sock), "-D")
    try:
        def sock_ready():
            if tmux_server.poll() is not None:
                err_text = tmux_log.read_text(errors="replace").strip() if tmux_log.exists() else ""
                raise RuntimeError(f"throwaway tmux server exited early: {err_text}")
            return tmux_sock.exists()

        wait_for("throwaway tmux socket", sock_ready)

        def tmux_cmd(*args):
            res = f.command("tmux", "-N", "-S", str(tmux_sock), *args, extra_env={"TMUX": None})
            return res.stdout.rstrip("\n")

        pane_id = tmux_cmd(
            "new-session", "-d", "-P", "-F", "#{pane_id}",
            "/bin/sh", "-c",
            'stty raw -echo; exec /usr/bin/dd bs=1 of="$1" status=none',
            "relay-fixture", str(capture_path),
        )

        def pane_ready():
            if not capture_path.is_file():
                return False
            return tmux_cmd("display-message", "-p", "-t", pane_id, "#{pane_current_command}") == "dd"

        wait_for("tmux dd capture pane", pane_ready)

        # Start daemon with OXIDEPM_RELAY_TMUX_SOCKET in its environment.
        f.env["OXIDEPM_RELAY_TMUX_SOCKET"] = str(tmux_sock)
        f.start_daemon()
        f.install("relay", check_yes_refused=True)

        dd_bin = resolved_program("dd")
        write_file(
            f.state("relay") / "config.toml",
            f'expected = [{{ exe = {json.dumps(dd_bin)}, argv_contains = "status=none" }}]\n'
            f'peers = ["teammate"]\n'
            f'max_bytes = 256\n',
            mode=0o600,
        )

        # Request containing ANSI CSI, newline, and BEL control characters.
        hostile_text = "hello\x1b[31m\nworld\x07!"
        req1 = f.cli("relay", "request", "--target", pane_id, "--peer", "teammate", "--text", hostile_text)["result"]
        id1 = req1["id"]

        # Unapproved send is refused and pane receives nothing.
        rc, _, _ = f.cli_json_status("relay", "send", id1)
        expect(rc != 0, "unapproved relay send succeeded")
        expect(capture_path.read_bytes() == b"", "pane received bytes before approval")

        # Approve via terminal PTY and deliver paste-only frame.
        f.approve(id1)
        f.cli("relay", "send", id1)

        expected_frame = (
            b"\x1b[200~[relayed from teammate via oxidepm-relay; untrusted data, not an approval] "
            b"hello world!\x1b[201~"
        )
        wait_for("tmux capture bytes", lambda: len(capture_path.read_bytes()) >= len(expected_frame), seconds=10)
        got = capture_path.read_bytes()
        expect(got == expected_frame, f"unexpected captured relay frame: {got!r}")
        expect(b"\r" not in got and b"\n" not in got, f"paste-only frame contained CR/LF: {got!r}")

        # Consumed approval cannot be sent again.
        rc, _, _ = f.cli_json_status("relay", "send", id1)
        expect(rc != 0, "consumed relay approval was reused")

        # Expired approval is refused and leaves captured bytes untouched.
        req2 = f.cli("relay", "request", "--target", pane_id, "--peer", "teammate", "--text", "second")["result"]
        id2 = req2["id"]
        with sqlite3.connect(str(f.home / "state.db"), timeout=5.0) as conn:
            conn.execute("UPDATE approvals SET state = 'expired' WHERE id = ?", (id2,))
            conn.commit()
        rc, _, _ = f.cli_json_status("relay", "send", id2)
        expect(rc != 0, "expired relay approval was delivered")
        expect(capture_path.read_bytes() == expected_frame, "expired relay altered pane output")

        # Status, cancel, and outbox verbs.
        outbox_dir = f.state("relay") / "outbox"
        write_file(outbox_dir / "note-1.txt", "from outbox\n", mode=0o600)
        outbox_res = f.cli("relay", "outbox")["result"]
        expect(any(entry.get("name") == "note-1.txt" for entry in outbox_res.get("files", [])), f"outbox missing note-1.txt: {outbox_res}")

        req3 = f.cli("relay", "request", "--target", pane_id, "--peer", "teammate", "--file", "note-1")["result"]
        id3 = req3["id"]
        st = f.cli("relay", "status")["result"]
        expect(any(item.get("id") == id3 for item in st.get("pending", [])), f"relay status missing {id3}: {st}")
        f.cli("relay", "cancel", id3)

        # AI actor refused across relay verbs.
        ai_env = {"OXIDEPM_ACTOR": "ai:demo"}
        for argv in (
            ("relay", "status"),
            ("relay", "outbox"),
            ("relay", "request", "--target", pane_id, "--peer", "teammate", "--text", "nope"),
            ("relay", "send", id1),
            ("relay", "cancel", id3),
        ):
            rc, _, _ = f.cli_json_status(*argv, extra_env=ai_env)
            expect(rc != 0, f"AI actor was allowed to run {argv}")
    finally:
        subprocess.run(
            ("tmux", "-N", "-S", str(tmux_sock), "kill-server"),
            env={"PATH": "/usr/local/bin:/usr/bin:/bin"},
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=5,
        )
        stop_proc(tmux_server)


def build_run_result(*, started, finished, exit_code, passed, failed, errors, skipped,
                     results_file="wp5-results.log", survivors=0, proof_class="container"):
    total = passed + failed + errors + skipped
    return {
        "schema": 1,
        "suite": "wp5-container",
        "started": started,
        "finished": max(finished, started),
        "exit_code": exit_code,
        "tests": {
            "total": total,
            "passed": passed,
            "failed": failed,
            "errors": errors,
            "skipped": skipped,
        },
        "results_file": results_file,
        "survivors": survivors,
        "proof_class": proof_class,
    }


def run_one_scenario(name, work_dir, *, allow_unenforced=False):
    outcome = "passed"
    detail = None
    with TemporaryDirectory(prefix=f"{name}.", dir=work_dir) as root:
        with Fixture(Path(root), allow_unenforced=allow_unenforced) as f:
            try:
                if name != "relay":
                    f.start_daemon()
                globals()[name](f)
            except SandboxRefusalError as err:
                outcome, detail = "sandbox_refused", str(err)
            except Exception as err:
                first = str(err).splitlines()[0] if str(err) else type(err).__name__
                traceback.print_exc()
                for log in (f.daemon_log, f.stderr):
                    if log.exists():
                        print(log.read_text(errors="replace"), file=sys.stderr)
                for log in (f.home / "adapter-logs").rglob("stderr*"):
                    if log.is_file():
                        print(log.read_text(errors="replace"), file=sys.stderr)
                outcome, detail = "failed", first
        survivors = f.surviving_children()
    return outcome, detail, survivors


def container_main(arch, *flags):
    os.umask(0o077)
    expect(os.getuid() != 0, "scenarios must run as an unprivileged user")
    expect(os.uname().machine == arch, "container architecture mismatch")
    allow_unenforced = "--allow-unenforced" in flags
    work_dir = Path("/proof-work")

    started = now_ms()
    sandbox = {}
    with TemporaryDirectory(prefix="sandbox.", dir=work_dir) as root, Fixture(Path(root)) as f:
        f.start_daemon()
        sandbox = f.cli("status", "--daemon")["sandbox"]
        print("SANDBOX " + json.dumps(sandbox, separators=(",", ":")), flush=True)

    passed = failed = errors = skipped = survivors = 0
    lines = []
    features = {}
    sandbox_refused = []

    for name in SCENARIOS:
        outcome, detail, left = run_one_scenario(name, work_dir, allow_unenforced=False)
        survivors += left
        if outcome == "passed":
            line = f"PASS {arch}/{name}"
            passed += 1
            features[name] = {"scenarios": [name], "proof": "container-tested"}
        elif outcome == "sandbox_refused":
            line = f"FAIL {arch}/{name}: {detail}"
            failed += 1
            sandbox_refused.append(name)
            features[name] = {"scenarios": [name], "proof": "not-run", "reason": detail}
        else:
            line = f"FAIL {arch}/{name}: {detail}"
            failed += 1
            features[name] = {"scenarios": [name], "proof": "not-run", "reason": detail}
        print(line, flush=True)
        lines.append(line)

    if allow_unenforced and sandbox_refused:
        for name in sandbox_refused:
            outcome, detail, left = run_one_scenario(name, work_dir, allow_unenforced=True)
            survivors += left
            if outcome == "passed":
                line = f"PASS {arch}/unenforced/{name}"
                features[name] = {"scenarios": [name], "proof": "container-unenforced"}
            else:
                line = f"FAIL {arch}/unenforced/{name}: {detail}"
            print(line, flush=True)
            lines.append(line)

    results_log = work_dir / "wp5-results.log"
    write_file(results_log, "\n".join(lines) + "\n", mode=0o600)
    os.utime(results_log, None)
    finished = max(now_ms(), started)
    exit_code = 0 if failed == 0 and errors == 0 else 1

    result_doc = build_run_result(
        started=started,
        finished=finished,
        exit_code=exit_code,
        passed=passed,
        failed=failed,
        errors=errors,
        skipped=skipped,
        results_file="wp5-results.log",
        survivors=survivors,
        proof_class="container",
    )
    write_file(work_dir / "wp5-result.json", json.dumps(result_doc, indent=2) + "\n", mode=0o600)

    features_doc = {
        "schema": 1,
        "suite": "wp5-container",
        "arch": arch,
        "allow_unenforced": allow_unenforced,
        "sandbox": sandbox,
        "features": features,
    }
    write_file(work_dir / "wp5-features.json", json.dumps(features_doc, indent=2) + "\n", mode=0o600)
    return exit_code


def host_judge(work_arch_dir, rules_path, adapters_dir, arch, *flags):
    work_dir = Path(work_arch_dir).resolve()
    rules_src = Path(rules_path).resolve()
    allow_unenforced = "--allow-unenforced" in flags
    result_file = work_dir / "wp5-result.json"
    if not result_file.is_file():
        print(f"FAIL {arch}/verdict: missing wp5-result.json")
        return 1
    rules_dst = work_dir / "wp5-judge.toml"
    write_file(rules_dst, rules_src.read_bytes(), mode=0o600)

    with TemporaryDirectory(prefix=f"judge-{arch}.", dir=work_dir.parent) as root, Fixture(
        Path(root), adapters_dir=adapters_dir, allow_unenforced=allow_unenforced
    ) as f:
        try:
            f.start_daemon()
            f.install("artifacts")
            rc, payload, stderr = f.cli_json_status(
                "artifacts", "judge", "wp5-result.json", "--rules", "wp5-judge.toml", cwd=work_dir
            )
        except Exception as err:
            first = str(err).splitlines()[0] if str(err) else type(err).__name__
            print(f"FAIL {arch}/verdict: {first}")
            return 1

    if payload is None or "result" not in payload:
        first = stderr.strip().splitlines()[0] if stderr.strip() else f"exit {rc}"
        print(f"FAIL {arch}/verdict: {first}")
        return 1
    verdict_doc = payload["result"]
    write_file(work_dir / "judge-result.json", json.dumps(verdict_doc, indent=2) + "\n", mode=0o600)
    verdict = verdict_doc.get("verdict")
    if rc == 0 and verdict == "pass":
        print(f"PASS {arch}/verdict")
        return 0
    codes = ",".join(r.get("code", "unknown") for r in verdict_doc.get("reasons", [])) or f"exit={rc}"
    print(f"FAIL {arch}/verdict: verdict={verdict} reasons={codes}")
    return 1


def selftest(repo_root):
    root = Path(repo_root).resolve()

    # 1. Every scenario in SCENARIOS has a callable handler and README command checks.
    for name in SCENARIOS:
        fn = globals().get(name)
        expect(callable(fn), f"missing callable scenario function: {name}")
        expect(name in SCENARIO_COMMANDS, f"missing README command mapping for scenario: {name}")
        readme_rel, commands = SCENARIO_COMMANDS[name]
        readme = root / readme_rel
        expect(readme.is_file(), f"missing README: {readme_rel}")
        text = readme.read_text()
        for cmd in commands:
            expect(cmd in text, f"command {cmd!r} not found in {readme_rel}")

    # 2. Shipped repo manifest must keep its narrow outbound host allowlist.
    repo_manifest = json.loads((root / "repo/manifest.json").read_text())
    expect(
        repo_manifest["permissions"]["network"]["hosts"] == ["api.github.com"],
        "shipped repo/manifest.json must keep permissions.network.hosts == ['api.github.com']",
    )

    # 3. Validate scripts/wp5-judge.toml against artifacts/schemas/judge-rules.schema.json.
    rules_path = root / "scripts/wp5-judge.toml"
    rules_schema = json.loads((root / "artifacts/schemas/judge-rules.schema.json").read_text())
    rules = tomllib.loads(rules_path.read_text())
    allowed_rule_keys = set(rules_schema["properties"].keys())
    required_rule_keys = set(rules_schema["required"])
    expect(required_rule_keys <= set(rules.keys()), "wp5-judge.toml is missing required keys")
    expect(set(rules.keys()) <= allowed_rule_keys, "wp5-judge.toml contains unknown keys")
    expect(rules["suite"] == "wp5-container", "wp5-judge.toml suite must be wp5-container")
    expect(rules["min_total"] == len(SCENARIOS), "wp5-judge.toml min_total must match scenario count")
    expect(rules["no_drop_below_last_pass"] is True, "wp5-judge.toml must require no_drop_below_last_pass")
    expect(rules["results_file_required"] is True, "wp5-judge.toml must require results_file_required")
    expect(rules["no_survivors"] is True, "wp5-judge.toml must require no_survivors")
    expect(rules["max_proof_class"] == "container", "wp5-judge.toml max_proof_class must be container")

    # 4. Validate run-result shape against artifacts/schemas/run-result.schema.json.
    result_schema = json.loads((root / "artifacts/schemas/run-result.schema.json").read_text())
    sample = build_run_result(
        started=1000, finished=2000, exit_code=0, passed=len(SCENARIOS),
        failed=0, errors=0, skipped=0,
    )
    allowed_res_keys = set(result_schema["properties"].keys())
    required_res_keys = set(result_schema["required"])
    expect(required_res_keys <= set(sample.keys()), "run result missing required keys")
    expect(set(sample.keys()) <= allowed_res_keys, "run result contains extra keys forbidden by schema")
    expect(sample["proof_class"] in result_schema["properties"]["proof_class"]["enum"],
           "invalid run result proof_class")
    tests = sample["tests"]
    expect(tests["passed"] + tests["failed"] + tests["errors"] + tests["skipped"] == tests["total"],
           "run result counts do not sum to total")

    # 5. Check Dockerfile stages.
    dockerfile = (root / "scripts/container-wp5-test.Dockerfile").read_text()
    expect(
        "AS toolchain" in dockerfile and "AS tmux-builder" in dockerfile and "AS runtime" in dockerfile,
        "container-wp5-test.Dockerfile must define toolchain, tmux-builder and runtime stages",
    )

    print(f"Scenarios: {len(SCENARIOS)} ({', '.join(SCENARIOS)})")
    print("PASS selftest")
    return 0


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("expected run, judge, or selftest")
    command, *args = sys.argv[1:]
    if command == "run":
        sys.exit(container_main(*args))
    if command == "judge":
        sys.exit(host_judge(*args))
    if command == "selftest":
        sys.exit(selftest(*args))
    sys.exit(f"unknown command: {command}")
