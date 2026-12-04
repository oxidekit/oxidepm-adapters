"""Exercise the packaged watch and view adapters through a real daemon."""

import ctypes
from datetime import datetime, timedelta, timezone
import hashlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import io
import json
import os
from pathlib import Path
import re
import select
import shlex
import socket
from socketserver import BaseRequestHandler, UnixStreamServer
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
from threading import Thread
import time
import traceback


SOURCE = Path("/sources/oxidepm-adapters")
BIN = Path("/proof-bin")
SCENARIOS = ("crash_loop", "login_breaker", "keyring", "leaks", "view", "controls")
NO_SANDBOX = "NOT PROVEN: this kernel cannot enforce the sandbox sentinel needs"
CSP = (
    "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; "
    "connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
)
KEY = "fixture-key-0123456789-abcdefghij"
SENTINEL_CONFIG = "poll_interval_secs = 1\ndebounce_ms = 0\nrate_limit_secs = 0\n"
DATE_TIME = re.compile(
    r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)",
    re.IGNORECASE | re.ASCII,
)


def expect(condition, message):
    if not condition:
        raise AssertionError(message)


def wait_for(description, check, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.08)
    raise RuntimeError(f"timed out waiting for {description}")


def read_json(path):
    return json.loads(path.read_text()) if path.exists() else None


def json_lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def write(path, contents):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(contents)
    return path


def utc_now():
    return datetime.now(timezone.utc)


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def proc_identity(pid):
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    except FileNotFoundError:
        return None
    if fields[0] in ("Z", "X"):
        return None
    return pid, int(fields[2]), int(fields[19])


class AdapterStartError(RuntimeError):
    pass


class Fixture:
    def __init__(self, root):
        self.root = root
        self.project = root / "project"
        self.project.mkdir()
        self.home = root / "state"
        self.user = root / "user"
        self.user.mkdir()
        self.env = dict(os.environ, HOME=str(self.user), OXIDEPM_HOME=str(self.home),
                        XDG_CONFIG_HOME=str(self.user / ".config"), TMPDIR=str(root))
        for name in ("OXIDEPM_SOCKET", "OXIDEPM_ACTOR", "OXIDEPM_TEST_LANDLOCK_ABI",
                     "OXIDEPM_SESSION_BUS", "DBUS_SESSION_BUS_ADDRESS"):
            self.env.pop(name, None)
        self.children = []
        self.stderr = root / "commands.stderr"
        self.daemon_log = root / "daemon.stderr"

    def __enter__(self):
        return self

    def __exit__(self, *_):
        for child in reversed(self.children):
            stop(child)

    def spawn(self, logfile, *args):
        with logfile.open("ab") as log:
            proc = subprocess.Popen(args, cwd=self.project, env=self.env, stdin=subprocess.DEVNULL,
                                    stdout=log, stderr=log, start_new_session=True)
        self.children.append(proc)
        return proc

    def command(self, *args, input_text=None, ok=True):
        result = subprocess.run(args, cwd=self.project, env=self.env, input=input_text, text=True,
                                capture_output=True, timeout=45)
        with self.stderr.open("a") as log:
            log.write(result.stderr)
        if ok and result.returncode:
            raise RuntimeError(f"{Path(args[0]).name} exited {result.returncode}")
        return result

    def cli(self, *args):
        return json.loads(self.command("oxidepm", "--json", *args).stdout)

    def rpc(self, request_type, **fields):
        envelope = {"protocol": 2, "request_id": "container-proof",
                    "request": {"type": request_type, **fields}}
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
                reply = self.rpc("hello", client="container-proof")
            except (FileNotFoundError, ConnectionRefusedError):
                return False
            return reply.get("phase", {}).get("state") == "ready"

        wait_for("the daemon to become ready", ready)

    def state(self, name):
        return self.home / "adapters" / "state" / name

    def install(self, name, config, manifest=None):
        if manifest is None:
            manifest = (SOURCE / name / "manifest.json").read_bytes()
        if isinstance(manifest, str):
            manifest = manifest.encode()
        exe = json.loads(manifest)["exec"]
        package = self.root / f"{name}.tar.gz"
        with tarfile.open(package, "w:gz", format=tarfile.GNU_FORMAT) as tar:
            for filename, body, mode in (("manifest.json", manifest, 0o644),
                                          (exe, (BIN / exe).read_bytes(), 0o755)):
                member = tarfile.TarInfo(filename)
                member.size = len(body)
                member.mode = mode
                tar.addfile(member, io.BytesIO(body))
        digest = hashlib.sha256(package.read_bytes()).hexdigest()
        options = ("--allow-reserved-name",) if name in ("notifier", "ui-web") else ()
        try:
            self.command("oxidepm", "adapter", "import", str(package), "--sha256", digest, *options)
            write(self.state(name) / "config.toml", config)
            fingerprint = self.cli("adapter", "info", name)["fingerprint"]
            self.command("oxidepm", "adapter", "enable", name, "--accept", fingerprint)

            def ready():
                info = self.cli("adapter", "info", name)
                return info["enabled"] and info["state"] == "ready"

            wait_for(f"{name} service readiness", ready)
        except (KeyError, RuntimeError) as err:
            raise AdapterStartError(f"{name} could not start: {err}") from err

    def adapter(self, name, *args):
        return self.cli(name, *args)["result"]

    def poll_adapter(self, name, *args):
        result = self.command("oxidepm", "--json", name, *args, ok=False)
        return None if result.returncode else json.loads(result.stdout)["result"]

    def start_app(self, name, script, adapters, crash=False):
        spec = {
            "id": 0, "name": name, "command": "/bin/sh", "mode": "cmd",
            "cwd": str(self.project), "args": ["-c", script], "adapters": adapters,
            "created_at": utc_now().isoformat(), "reap_on_exit": True,
            "restart_policy": {"auto_restart": crash, "max_restarts": 1,
                               "restart_delay_ms": 50, "crash_window_secs": 60},
        }
        reply = self.rpc("start", spec=spec)
        expect(reply["type"] == "started", f"{name} fixture did not start")
        return reply["id"]

    def app(self, app_id):
        return next(row for row in self.rpc("status_snapshot")["apps"] if row["id"] == app_id)

    def tree(self, app_id, name):
        leader = wait_for(f"{name} leader", lambda: self.app(app_id).get("pid"))
        child_file = self.project / f"{name}.pid"
        child = wait_for(f"{name} child", lambda: child_file.exists() and child_file.read_text().strip())
        leader = proc_identity(leader)
        child = proc_identity(int(child))
        expect(leader and child and leader[0] == leader[1] == child[1],
               f"{name} fixture has an unexpected process group")
        return leader, child

    def start_sentinel(self, config=""):
        self.install("sentinel", SENTINEL_CONFIG + config)
        try:
            wait_for("Sentinel's first status poll",
                     lambda: (self.poll_adapter("sentinel", "status") or {}).get("source") == "ready")
        except RuntimeError as err:
            raise AdapterStartError(str(err)) from err


class Webhook:
    def __enter__(self):
        messages = self.messages = []

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                messages.append(payload["message"])
                self.send_response(200)
                self.end_headers()

            def log_message(self, *_):
                pass

        self.server = HTTPServer(("127.0.0.1", 0), Handler)
        self.thread = Thread(target=self.server.serve_forever)
        self.thread.start()
        self.url = f"http://127.0.0.1:{self.server.server_port}/spool"
        return self

    def __exit__(self, *_):
        self.server.shutdown()
        self.thread.join()
        self.server.server_close()


def spool_files(state):
    return sorted(path for path in (state / "alerts").glob("*.json") if path.stem.isdecimal())


def crash_loop(f):
    f.start_sentinel()
    state = f.state("sentinel")
    feed_path = state / "feed.json"
    spool = state / "alerts"
    manifest = f.command(str(SOURCE / "notifier/tools/spool-manifest.sh"), str(f.home)).stdout
    with Webhook() as hook:
        f.install("notifier", f"""[webhook]
url = {json.dumps(hook.url)}
[spool]
enabled = true
dir = {json.dumps(str(spool))}
sentinel_apps = ["worker"]
""", manifest)
        script = write(f.project / "worker.sh", "exit 1\n")
        app = f.start_app("worker", "exec /bin/sh worker.sh", {"sentinel": {}}, crash=True)
        wait_for("worker to exhaust crash restarts", lambda: f.app(app)["state"] == "errored")
        wait_for("the crash feed", lambda: (read_json(feed_path) or {}).get("unresolved") == 1)
        wait_for("the crash notification", lambda: hook.messages)
        feed = read_json(feed_path)
        records = f.adapter("sentinel", "sent")
        files = spool_files(state)
        expect(len(records) == len(files) == feed["unresolved"] == len(feed["items"]) == 1,
               "expected one ledger record, one spool file and one open item")
        item = feed["items"][0]
        alert = read_json(files[0])
        expect(item["kind"] == "crash_loop" and alert["item"] == item["id"]
               and alert["transition"] == records[0]["transition"] == "NEW",
               "the ledger, spool and feed disagree on the new crash")
        expect(len(hook.messages) == 1 and hook.messages[0].startswith("NEW crash_loop on worker "),
               "Notifier did not deliver exactly one new crash message")

        script.write_text("exec sleep 120\n")
        f.command("oxidepm", "restart", "worker")
        wait_for("the fixed worker to run", lambda: f.app(app)["state"] == "running")
        wait_for("the crash item to resolve", lambda: read_json(feed_path)["unresolved"] == 0)
        records = f.adapter("sentinel", "sent")
        files = spool_files(state)
        expect([record["transition"] for record in records] == ["NEW", "RESOLVED"]
               and len(files) == 2 and read_json(files[1])["item"] == item["id"],
               "the fixed worker did not produce exactly one matching resolution")
        wait_for("the resolution notification", lambda: len(hook.messages) >= 2)
        expect(len(hook.messages) == 2 and hook.messages[1].startswith("RESOLVED crash_loop on worker "),
               "Notifier delivered a duplicate or incorrect crash transition")


def login_breaker(f):
    f.start_sentinel('''
[[log_rules]]
name = "login-lines"
literal = "Waiting for authentication"
apps = ["first", "second"]
count = 2
window_secs = 60
action = "flag"

[login_breaker]
apps = ["first", "second"]
count = 3
window_minutes = 1
hold_secs = 120
''')
    apps = {}
    trees = {}
    for name in ("first", "second"):
        script = f"""sleep 180 &
child=$!
printf '%s\\n' "$child" > {name}.pid
printf '%s\\n' 'Waiting for authentication' 'Waiting for authentication'
while [ ! -f {name}.more ]; do sleep 0.1; done
printf '%s\\n' 'Open this URL: https://example.invalid/login'
wait "$child"
"""
        apps[name] = f.start_app(name, script, {"sentinel": {"log_stream": True}})
        trees[name] = f.tree(apps[name], name)

    def items(kind):
        return [item for item in f.adapter("sentinel", "items") if item["kind"] == kind]

    wait_for("both apps' login output", lambda: len(items("log_pattern:login-lines")) == 2)
    expect(not items("login_breaker"), "the breaker tripped before the threshold")
    started = utc_now()
    write(f.project / "first.more", "")
    wait_for("the first app to stop", lambda: f.app(apps["first"])["state"] == "stopped")
    trips = wait_for("the breaker item", lambda: [item for item in items("login_breaker")
                                                 if "app stopped" in item["detail"]])
    hold = f.app(apps["first"])
    expiry = datetime.fromisoformat(hold["hold_until"].replace("Z", "+00:00"))
    expect(started < expiry <= utc_now() + timedelta(seconds=120),
           "the first app's hold has an invalid expiry")
    expect(hold["hold_reason"] == "Sentinel login circuit breaker"
           and len(trips) == 1 and len(items("login_breaker")) == 1
           and trips[0]["label"] == "first" and hold["hold_until"] in trips[0]["detail"],
           "expected one breaker item matching the first app and its hold")
    wait_for("the first process group to exit", lambda: all(proc_identity(p[0]) is None
                                                            for p in trees["first"]))
    other = f.app(apps["second"])
    expect(other["state"] == "running" and other["pid"] == trees["second"][0][0]
           and other["hold_until"] is None and other["hold_reason"] is None
           and all(proc_identity(p[0]) == p for p in trees["second"]),
           "the breaker changed the second app or its process group")


class SessionBus(UnixStreamServer):
    """Keep the granted socket inode while switching between the two fake services."""

    def __init__(self, path, backend):
        self.backend = backend
        super().__init__(str(path), BusConnection)
        self.thread = Thread(target=self.serve_forever)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.shutdown()
        self.thread.join()
        self.server_close()


class BusConnection(BaseRequestHandler):
    def handle(self):
        with socket.socket(socket.AF_UNIX) as backend:
            backend.settimeout(5)
            backend.connect(str(self.server.backend))
            self.request.settimeout(5)
            destinations = {backend: self.request, self.request: backend}
            while readable := select.select(list(destinations), [], [], 5)[0]:
                for source in readable:
                    data = source.recv(65536)
                    if not data:
                        return
                    destinations[source].sendall(data)


def keyring(f):
    bus = f.root / "session.sock"
    locked = f.root / "locked.sock"
    unlocked = f.root / "unlocked.sock"
    for path, state in ((locked, "--locked"), (unlocked, "--unlocked")):
        f.spawn(f.root / "bus.stderr", str(BIN / "fake_secret_service"), str(path), state)
        wait_for(f"the {state[2:]} fake session bus", path.is_socket)
    f.env["OXIDEPM_SESSION_BUS"] = str(bus)
    f.env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={bus}"
    with SessionBus(bus, locked) as session_bus:
        exercise_keyring(f, session_bus, unlocked)


def exercise_keyring(f, session_bus, unlocked):
    f.start_daemon()
    f.start_sentinel('''
[rules.keyring]
enabled = true
interval_secs = 10

[rules.keyring.unlock_hook]
name = "desktop"
ttl_secs = 120
''')
    wait_for("the locked keyring item", lambda: any(row["kind"] == "keyring"
                                                    for row in f.adapter("sentinel", "items")))
    approvals = wait_for("the keyring approval request", lambda: f.cli("approvals", "list"))
    expect(len(approvals) == 1 and approvals[0]["state"] == "pending"
           and approvals[0]["kind"] == "sentinel.keyring-unlock"
           and approvals[0]["requester"] == "adapter:sentinel", "expected one pending hook approval")
    approval = approvals[0]["id"]
    config = f.user / ".config" / "oxidepm-sentinel-hook"
    marker = f.project / "marker"
    count = f.project / "hook-runs"
    write(config / "hooks.conf",
          f"desktop=touch {shlex.quote(str(marker))}; printf 'run\\n' >> {shlex.quote(str(count))}\n")
    ready = f.state("sentinel") / "hooks/ready/desktop.json"
    helper = ("script", "-qec", str(SOURCE / "sentinel/helpers/run-unlock-hook.sh"), "/dev/null")
    proc = f.spawn(f.root / "helper.stderr", *helper)
    wait_for("the helper to start watching", (config / "done").is_file)
    time.sleep(3.2)
    expect(proc.poll() is None and not ready.exists() and not marker.exists() and not count.exists(),
           "the keyring hook ran before approval or the helper exited")
    stop(proc)

    approve = ("script", "-qec", shlex.join(("oxidepm", "approvals", "approve", approval)), "/dev/null")
    f.command(*approve, input_text="approve\n")
    wait_for("the Sentinel hook signal", ready.is_file)
    signal = read_json(ready)
    original = ready.stat().st_ino
    expect(signal["approval"] == approval and set(ready.parent.iterdir()) == {ready}
           and f.cli("approvals", "show", approval)["state"] == "consumed",
           "the ready directory does not contain exactly one consumed approval")
    repeated = f.command(*approve, input_text="approve\n", ok=False)
    expect(repeated.returncode != 0 and ready.stat().st_ino == original and read_json(ready) == signal,
           "a repeated approval rewrote the hook signal or succeeded")
    f.spawn(f.root / "helper.stderr", *helper)
    wait_for("the approved marker and removal of the ready file",
             lambda: marker.is_file() and not ready.exists())

    session_bus.backend = unlocked
    wait_for("the keyring item to clear", lambda: not any(row["kind"] == "keyring"
                                                         for row in f.adapter("sentinel", "items")))
    expect(count.read_text().splitlines() == ["run"]
           and (config / "done").read_text().splitlines() == [approval]
           and not list(ready.parent.iterdir()) and len(f.cli("approvals", "list")) == 1,
           "the helper or approval was repeated")


def leaks(f):
    f.start_sentinel()
    token = f.adapter("sentinel", "canary", "new", "container")["token"]
    write(f.project / "input", token + "\n")
    f.start_app("publisher", "cat input; exec sleep 120", {"sentinel": {"log_stream": True}})
    item = wait_for("a critical canary item", lambda: next(
        (row for row in f.adapter("sentinel", "items")
         if row["kind"] == "canary:container" and row["severity"] == "critical"), None))

    f.command("git", "init", "-q", "-b", "main")
    f.install("sentinel-scan", f"""poll_interval_secs = 300
[[repos]]
label = "fixture"
path = {json.dumps(str(f.project))}
""")
    # Assemble a disposable shape in the fixture; there are no credentials here.
    header = "".join(("-----", "BEGIN ", "PRIVATE", " KEY", "-----"))
    payload = "disposable-" + os.urandom(16).hex()
    write(f.project / "commit-only.txt", f"{header} {payload}\n")
    f.command("git", "add", "commit-only.txt")
    f.command("env", "GIT_AUTHOR_NAME=Fixture", "GIT_AUTHOR_EMAIL=fixture@example.invalid",
              "GIT_COMMITTER_NAME=Fixture", "GIT_COMMITTER_EMAIL=fixture@example.invalid",
              "git", "commit", "-qm", "Add sample")
    f.adapter("sentinel-scan", "scan-now")
    diff_items = f.adapter("sentinel-scan", "items")
    expect(any(row["kind"] == "leak:private_key" and row["severity"] == "critical" for row in diff_items),
           "Sentinel Scan did not report the synthetic commit")
    # The source fixture and the app's own stdout contain the inputs by construction.
    # All published state, daemon diagnostics and adapter stderr must omit them.
    paths = [f.home / "adapters/state", f.home / "adapter-logs", f.home / "audit",
             f.stderr, f.daemon_log]
    for adapter in ("sentinel", "sentinel-scan"):
        state = f.state(adapter)
        expect((state / "feed.json").is_file() and (state / "sent.jsonl").is_file()
               and spool_files(state), f"{adapter} did not publish its feed, ledger and spool")
    evidence = json_lines(f.state("sentinel") / "log-evidence.jsonl")
    expect(any(row["id"] in item["evidence_ids"] and row["snippet"] == "[redacted]"
               for row in evidence), "the canary evidence does not identify a redacted line")
    outputs = [json.dumps([item, diff_items]).encode()]
    for path in paths:
        for file in path.rglob("*") if path.is_dir() else [path]:
            if file.is_file():
                outputs.append(file.read_bytes())
    for value in (token, header, payload):
        expect(all(value.encode() not in body for body in outputs),
               "found synthetic source text in published state or diagnostics")


class Web:
    def __init__(self, f, *, controls=False):
        self.source = f.state("ui-web") / "sources"
        self.port = 9615
        f.install("ui-web", f'listen = "127.0.0.1:{self.port}"\nkey = "{KEY}"\n'
                  f'controls = {str(controls).lower()}\n')
        wait_for("the dashboard HTTP listener", self.listening)

    def listening(self):
        try:
            return self.request("GET", "/api/health")[0] == 200
        except ConnectionRefusedError:
            return False

    def request(self, method, path, body=None, *, token=None, host=None, key=KEY):
        headers = {}
        if key is not None:
            headers["X-API-Key"] = key
        if host is not None:
            headers["Host"] = host
        if token is not None:
            headers["X-OXD-Confirm"] = token
        if body is not None:
            headers["Content-Type"] = "application/json"
        conn = HTTPConnection("127.0.0.1", self.port, timeout=10)
        try:
            conn.request(method, path, None if body is None else json.dumps(body), headers)
            response = conn.getresponse()
            return response.status, response.headers, response.read()
        finally:
            conn.close()

    def json(self, method, path, body=None, *, status=200, code=None, **headers):
        actual, _, content = self.request(method, path, body, **headers)
        expect(actual == status, f"{method} {path} returned {actual}, expected {status}")
        payload = json.loads(content)
        if code:
            expect(payload["code"] == code, f"{method} {path} returned an unexpected error code")
        return payload

    def confirm(self):
        return self.json("POST", "/api/confirm")["confirm"]


def view(f):
    from jsonschema import Draft202012Validator, FormatChecker

    formats = FormatChecker()

    @formats.checks("date-time", raises=ValueError)
    def date_time(value):
        if not isinstance(value, str):
            return True
        if not DATE_TIME.fullmatch(value):
            return False
        datetime.fromisoformat(value.upper())
        return True

    web = Web(f)
    app = f.start_app("view-worker", "exec sleep 120", {"ui-web": {}})
    wait_for("the view worker to run", lambda: f.app(app)["state"] == "running")
    write(web.source / "lanes/view-worker.json",
          json.dumps({"schema": 1, "name": "view-worker", "waits_on": ["queued-worker"]}))
    write(web.source / "lanes/queued-worker.json",
          json.dumps({"schema": 1, "name": "queued-worker", "wait_reason": "Waiting for capacity"}))
    document = web.json("GET", "/api/lanes")
    schema = read_json(SOURCE / "ui-web/schemas/lanes-document.schema.json")
    Draft202012Validator(schema, format_checker=formats).validate(document)
    expect({row["name"]: row["id"] for row in document["lanes"]}
           == {"view-worker": app, "queued-worker": None}, "the lane document did not join the fixture")
    expect(document["edges"] == [{"from": "view-worker", "to": "queued-worker"}],
           "the lane document omitted the dependency")
    status, headers, body = web.request("GET", "/", key=None)
    expect(status == 200 and headers["Content-Security-Policy"] == CSP and b'id="lanes"' in body,
           "the dashboard shell or its CSP did not match")
    expect(web.request("GET", "/", host="unlisted.invalid")[0] == 403, "shell accepted the wrong Host")
    web.json("GET", "/api/lanes", status=401, key=None)

    approval = f.rpc("approval.request", kind="repo.publish", subject="fixture",
                     purpose="Publish fixture notes")["approval"]["id"]
    question = {"text": "Which build?", "options": ["debug", "release"],
                "recommended_default": "debug", "timeout_secs": 60,
                "asked_by": "fixture", "asked_at": utc_now().isoformat()}
    write(web.source / "questions.jsonl", "".join(json.dumps(row) + "\n" for row in (
        dict(question, id="build", kind="choice"), dict(question, id=approval, kind="approval"),
    )))
    answer_path = "/api/questions/build/answer"
    proposed = {"answer": "release"}
    answers = web.source / "answers.jsonl"
    web.json("POST", answer_path, proposed, status=403, code="E_CONFIRM_REQUIRED")
    expect(not answers.exists(), "an unconfirmed answer was written")
    web.json("POST", answer_path, proposed, token=web.confirm())
    web.json("POST", answer_path, proposed, token=web.confirm(), status=409, code="E_ALREADY_ANSWERED")
    web.json("POST", f"/api/questions/{approval}/answer", proposed, token=web.confirm(),
             status=409, code="E_APPROVAL_TERMINAL")
    rows = json_lines(answers)
    expect(len(rows) == 1 and rows[0]["id"] == "build" and rows[0]["answer"] == "release"
           and rows[0]["actor"] == "human:web", "the answer queue does not contain exactly one answer")
    expect(f.cli("approvals", "show", approval)["state"] == "pending",
           "the dashboard changed the daemon approval")


def controls(f):
    web = Web(f, controls=True)
    apps = {}
    trees = {}
    for name in ("first", "second"):
        apps[name] = f.start_app(name, f'sleep 180 & printf "%s\\n" "$!" > {name}.pid; wait',
                                 {"ui-web": {}})
        trees[name] = f.tree(apps[name], name)
    path = "/api/controls/stop-tree"
    app_id = apps["first"]
    plan = {"app": app_id, "dry_run": True}
    apply = {"app": app_id, "dry_run": False}
    web.json("POST", path, apply, token=web.confirm(), status=409, code="E_PLAN_REQUIRED")
    web.json("POST", path, plan)
    web.json("POST", path, apply, status=403, code="E_CONFIRM_REQUIRED")
    expect(all(proc_identity(p[0]) == p for tree in trees.values() for p in tree),
           "a dry run or refused request changed a process group")
    result = web.json("POST", path, apply, token=web.confirm())["data"]
    expect(result["type"] == "stopped" and result["count"] == 1
           and result["items"][0]["id"] == app_id, "the dashboard stopped an unexpected app")
    wait_for("the first process group to stop", lambda: all(proc_identity(p[0]) is None
                                                            for p in trees["first"]))
    second = f.app(apps["second"])
    expect(f.app(app_id)["state"] == "stopped" and second["state"] == "running"
           and second["pid"] == trees["second"][0][0]
           and all(proc_identity(p[0]) == p for p in trees["second"]),
           "the other lane or its child changed")
    rows = json_lines(f.state("ui-web") / "audit.jsonl")
    audit = {(row.get("outcome"), row.get("reason")) for row in rows
             if row.get("action") == "stop-tree" and row.get("app") == app_id}
    expect({("refused", "E_PLAN_REQUIRED"), ("refused", "E_CONFIRM_REQUIRED"),
            ("planned", "OK"), ("succeeded", "OK")} <= audit,
           "the control audit lacks a plan, denial or successful stop")


def container_main(arch):
    os.umask(0o077)
    expect(os.getuid() != 0, "the scenarios must run as an unprivileged user")
    expect(os.uname().machine == arch, "the container reported the wrong architecture")
    with TemporaryDirectory(prefix="sandbox.", dir="/proof-work") as root, Fixture(Path(root)) as f:
        f.start_daemon()
        sandbox = f.cli("status", "--daemon")["sandbox"]
        print("SANDBOX " + json.dumps(sandbox, separators=(",", ":")), flush=True)
        if not sandbox["landlock_unix_connect"]:
            print(NO_SANDBOX, flush=True)
            return 1
    rc = 0
    for scenario in SCENARIOS:
        with TemporaryDirectory(prefix=f"{scenario}.", dir="/proof-work") as root, Fixture(Path(root)) as f:
            try:
                if scenario != "keyring":
                    f.start_daemon()
                globals()[scenario](f)
            except Exception as err:
                print(f"FAIL {arch}/{scenario}: {str(err).splitlines()[0] if str(err) else type(err).__name__}",
                      flush=True)
                traceback.print_exc()
                if scenario != "leaks":
                    for log in (f.daemon_log, f.stderr):
                        if log.exists():
                            print(log.read_text(errors="replace"), file=sys.stderr)
                    for log in (f.home / "adapter-logs").rglob("stderr*"):
                        if log.is_file():
                            print(log.read_text(errors="replace"), file=sys.stderr)
                if isinstance(err, AdapterStartError):
                    return 1
                rc = 1
            else:
                print(f"PASS {arch}/{scenario}", flush=True)
    return rc


def read_log(path):
    return path.read_text(errors="replace").splitlines() if path.exists() else []


def summarize(work, adapters_commit, core_commit, cross):
    report = {
        "adapters_commit": adapters_commit, "core_commit": core_commit,
        "run_at": utc_now().isoformat(), "architectures": {},
    }
    # The supported launcher host is Linux x86_64.
    abi = ctypes.CDLL(None, use_errno=True).syscall(444, 0, 0, 1)
    report["host_landlock_abi"] = abi if abi > 0 else None
    rc = 0
    for arch in ("x86_64", "aarch64"):
        emulated_skip = arch == "aarch64" and cross != "true"
        log = read_log(work / f"{arch}.log")
        browser_log = read_log(work / f"{arch}-browser.log")
        sandbox = next((json.loads(line[8:]) for line in log if line.startswith("SANDBOX ")), {})
        excluded = NO_SANDBOX in log
        if excluded:
            print(NO_SANDBOX)
        results = {}
        report["architectures"][arch] = {
            "landlock_abi": sandbox.get("landlock_abi"),
            "landlock_unix_connect": sandbox.get("landlock_unix_connect"),
            "scenarios": results,
        }
        for name in (*SCENARIOS, "browser", "hold_release"):
            label = f"{arch}/{name}"
            lines = [line for line in log + browser_log
                     if line == f"PASS {label}" or line.startswith(f"FAIL {label}: ")]
            proof = "not-run"
            status = "not-run"
            reason = None
            if emulated_skip:
                reason = "no emulation available"
            elif name == "hold_release":
                reason = "not included"
            elif excluded:
                reason = NO_SANDBOX
            elif name == "browser" and "BROWSER UNAVAILABLE" in browser_log:
                reason = "Chromium could not be installed"
                print(f"{label}: SKIPPED ({reason})")
            elif len(lines) == 1:
                proof = "container-tested"
                status = "passed" if lines[0].startswith("PASS ") else "failed"
                if status == "failed":
                    reason = lines[0].split(": ", 1)[1]
                    rc = 1
                print(lines[0])
            else:
                reason = "multiple results" if lines else "no scenario result"
            if status == "not-run" and name != "hold_release" and not emulated_skip:
                if not (name == "browser" and "BROWSER UNAVAILABLE" in browser_log):
                    print(f"FAIL {label}: {reason}")
                    rc = 1
            results[name] = {"status": status, "proof_level": proof}
            if reason:
                results[name]["reason"] = reason
    (work / "wp3a-results.json").write_text(json.dumps(report, indent=2) + "\n")
    return rc


if __name__ == "__main__":
    command, *args = sys.argv[1:]
    if command == "run":
        sys.exit(container_main(*args))
    if command == "summarize":
        sys.exit(summarize(Path(args[0]), *args[1:]))
    sys.exit("expected run or summarize")
