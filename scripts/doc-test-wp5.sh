#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat >&2 <<EOF
Usage:
  $0 --selftest
  $0 <private-work-dir> <cargo-target-dir>
EOF
    exit 2
}

selftest=false
while [[ $# -gt 0 ]]; do
    case "$1" in
        --selftest) selftest=true; shift ;;
        -h|--help) usage ;;
        --) shift; break ;;
        -*) usage ;;
        *) break ;;
    esac
done

root=$(cd -- "$(dirname -- "$0")/.." && pwd -P)

run_python_helper() {
    python3 - "$@" <<'PY'
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
from threading import Thread
import time

PAGES = (
    "docs/recipes/agents-without-keys.md",
    "docs/recipes/secrets.md",
    "docs/recipes/repo.md",
    "docs/recipes/privilege-rules.md",
    "docs/recipes/relay.md",
)

MANIFEST_LINKS = (
    ("docs/recipes/secrets.md", "secrets/manifest.json"),
    ("docs/recipes/repo.md", "repo/manifest.json"),
    ("docs/recipes/privilege-rules.md", "privilege-rules/manifest.json"),
    ("docs/recipes/relay.md", "relay/manifest.json"),
)

SHELL_LANGS = {"sh", "bash", "shell", "zsh", "console"}
LINUX_LINE = "OxidePM runs on Linux (x86_64 and aarch64)."
SAME_USER_PHRASE = "policy, not a wall while agents run as the same user"
PRIV_WARN_PHRASE = "worthless while an agent can read your sudo password"
REPO_HOST_PHRASE = "not enforced per host"
FORBIDDEN_WORDS = (
    "macos",
    "mac os",
    "darwin",
    "cannot reveal secrets",
    "cannot touch protected",
    "enforced per host by the kernel",
)


def parse_blocks(text, path_label):
    """Extract fenced blocks and validate shell-block tagging rules."""
    lines = text.splitlines()
    blocks = []
    i = 0
    while i < len(lines):
        m = re.match(r"^(`{3,}|~{3,})(.*)$", lines[i])
        if not m:
            i += 1
            continue
        fence = m.group(1)
        info = m.group(2).strip()
        start_line = i + 1
        i += 1
        body = []
        closed = False
        while i < len(lines):
            if lines[i].startswith(fence[0] * len(fence)) and lines[i].strip() == fence[0] * len(lines[i].strip()):
                closed = True
                i += 1
                break
            body.append(lines[i])
            i += 1
        if not closed:
            raise ValueError(f"{path_label}:{start_line}: unclosed code fence")
        blocks.append({"line": start_line, "info": info, "body": "\n".join(body)})

    test_cases = []
    notest_count = 0
    idx = 0
    while idx < len(blocks):
        blk = blocks[idx]
        tokens = blk["info"].split()
        lang = tokens[0].lower() if tokens else ""
        if lang in SHELL_LANGS:
            if blk["info"] == "sh test":
                if idx + 1 >= len(blocks) or blocks[idx + 1]["info"] != "expect":
                    raise ValueError(
                        f"{path_label}:{blk['line']}: 'sh test' block must be followed by an 'expect' block"
                    )
                exp = blocks[idx + 1]
                if not exp["body"].strip():
                    raise ValueError(f"{path_label}:{exp['line']}: empty 'expect' block")
                test_cases.append({
                    "line": blk["line"],
                    "script": blk["body"],
                    "expect": exp["body"],
                })
                idx += 2
                continue
            if blk["info"] == "sh notest":
                first_lines = blk["body"].splitlines()
                if not first_lines or not re.match(r"^#\s*notest:\s+\S", first_lines[0]):
                    raise ValueError(
                        f"{path_label}:{blk['line']}: 'sh notest' block must start with '# notest: <reason>'"
                    )
                notest_count += 1
                idx += 1
                continue
            raise ValueError(
                f"{path_label}:{blk['line']}: untagged shell block {blk['info']!r} (use 'sh test' or 'sh notest')"
            )
        if blk["info"] == "expect":
            raise ValueError(f"{path_label}:{blk['line']}: stray 'expect' block without preceding 'sh test'")
        idx += 1
    return test_cases, notest_count


def line_matches(pattern_line, actual_line):
    if pattern_line == "...":
        return True
    if "..." not in pattern_line:
        return pattern_line == actual_line
    regex = "^" + ".*".join(re.escape(part) for part in pattern_line.split("...")) + "$"
    return re.match(regex, actual_line) is not None


def match_expect(expected_text, actual_text):
    """Line-based match supporting '...' as a wildcard line (0+ lines) or inline wildcard."""
    exp = [line.rstrip() for line in expected_text.replace("\r", "").splitlines()]
    act = [line.rstrip() for line in actual_text.replace("\r", "").splitlines()]
    while exp and exp[-1] == "":
        exp.pop()
    while act and act[-1] == "":
        act.pop()

    memo = {}

    def dp(ei, ai):
        key = (ei, ai)
        if key in memo:
            return memo[key]
        if ei == len(exp) and ai == len(act):
            res = True
        elif ei == len(exp):
            res = False
        elif exp[ei] == "...":
            res = dp(ei + 1, ai) or (ai < len(act) and dp(ei, ai + 1))
        elif ai == len(act):
            res = False
        else:
            res = line_matches(exp[ei], act[ai]) and dp(ei + 1, ai + 1)
        memo[key] = res
        return res

    return dp(0, 0)


def check_page_text(text, path_label):
    if LINUX_LINE not in text:
        raise ValueError(f"{path_label}: missing required sentence {LINUX_LINE!r}")
    normalized = re.sub(r"\s+", " ", text.lower())
    if path_label in ("docs/recipes/agents-without-keys.md", "docs/recipes/secrets.md"):
        if SAME_USER_PHRASE not in normalized:
            raise ValueError(f"{path_label}: missing required phrase {SAME_USER_PHRASE!r}")
    if path_label in ("docs/recipes/agents-without-keys.md", "docs/recipes/privilege-rules.md"):
        if PRIV_WARN_PHRASE not in normalized:
            raise ValueError(f"{path_label}: missing required warning {PRIV_WARN_PHRASE!r}")
    if path_label in ("docs/recipes/agents-without-keys.md", "docs/recipes/repo.md"):
        if REPO_HOST_PHRASE not in normalized:
            raise ValueError(f"{path_label}: missing required outbound host boundary {REPO_HOST_PHRASE!r}")
    for phrase in FORBIDDEN_WORDS:
        if phrase in normalized:
            raise ValueError(f"{path_label}: forbidden phrase {phrase!r}")
    for line_no, line in enumerate(text.splitlines(), 1):
        for prefix in ("/home/", "/mnt/"):
            if prefix in line:
                raise ValueError(f"{path_label}:{line_no}: private path prefix {prefix!r}")


def missing_subcommands(args_summary, text):
    """Return the subcommands of an args summary that the page never names.

    Slash-joined entries are separate subcommands, and an option such as
    '--accept' does not count as naming 'accept'.
    """
    missing = []
    for chunk in args_summary.split("|"):
        words = chunk.split()
        for tok in words[0].split("/") if words else ():
            if not re.match(r"^[a-z][a-z-]*$", tok):
                continue
            if not re.search(rf"(?<![\w-]){tok}(?![\w-])", text):
                missing.append(tok)
    return missing


def cmd_selftest(repo_root):
    root = Path(repo_root).resolve()

    # Self-check parser rejects untagged shell blocks and matcher handles wildcards.
    try:
        parse_blocks("```sh\necho hi\n```\n", "synthetic")
    except ValueError:
        pass
    else:
        raise AssertionError("parser failed to reject an untagged shell block")

    try:
        parse_blocks("```sh notest\necho hi\n```\n", "synthetic")
    except ValueError:
        pass
    else:
        raise AssertionError("parser failed to reject 'sh notest' without reason")

    assert match_expect("a\n...\nc", "a\nb1\nb2\nc")
    assert match_expect("a\n...\nc", "a\nc")
    assert match_expect("ci: ...", "ci: failure")
    assert not match_expect("a\nb", "a\nc")
    assert missing_subcommands("list | inbox/accept", "list --accept") == ["inbox", "accept"]
    assert missing_subcommands("inbox [show ID] | accept ID", "`inbox | accept`") == []
    assert missing_subcommands("rotate | rotate-apply", "rotate-apply") == ["rotate"]

    total_test = 0
    total_notest = 0
    for rel in PAGES:
        path = root / rel
        if not path.is_file():
            raise FileNotFoundError(f"missing doc page: {rel}")
        text = path.read_text()
        check_page_text(text, rel)
        cases, notest = parse_blocks(text, rel)
        if not cases:
            raise ValueError(f"{rel}: expected at least one 'sh test' block")
        total_test += len(cases)
        total_notest += notest
        print(f"Page {rel}: sh_test={len(cases)} sh_notest={notest}")

    # Verify every manifest verb and subcommand is named in its reference page.
    for rel, manifest_rel in MANIFEST_LINKS:
        text = (root / rel).read_text()
        manifest = json.loads((root / manifest_rel).read_text())
        for verb in manifest.get("provides", {}).get("verbs", []):
            name = verb["name"]
            if name not in text:
                raise ValueError(f"{rel}: manifest verb {name!r} from {manifest_rel} not mentioned")
            for tok in missing_subcommands(verb.get("args_summary", ""), text):
                raise ValueError(f"{rel}: subcommand {tok!r} from {manifest_rel} not mentioned")

    print(f"Total: pages={len(PAGES)} sh_test={total_test} sh_notest={total_notest}")
    print("PASS doc-test-wp5 selftest")
    return 0


def start_daemon(home, project, env, log_path):
    with log_path.open("ab") as log:
        proc = subprocess.Popen(
            ["oxidepmd"],
            cwd=project,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=log,
            start_new_session=True,
        )
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError("oxidepmd exited during startup")
        try:
            with socket.socket(socket.AF_UNIX) as conn:
                conn.settimeout(5)
                conn.connect(str(home / "daemon.sock"))
                envelope = {
                    "protocol": 2,
                    "request_id": "doc-test-wp5",
                    "request": {"type": "hello", "client": "doc-test-wp5"},
                }
                conn.sendall((json.dumps(envelope) + "\n").encode())
                with conn.makefile("rb") as fh:
                    reply = json.loads(fh.readline())["response"]
                if reply.get("phase", {}).get("state") == "ready":
                    return proc
        except (FileNotFoundError, ConnectionRefusedError):
            time.sleep(0.08)
    raise RuntimeError("timed out waiting for oxidepmd")


def stop_proc(proc):
    if proc.poll() is None:
        proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


class LoopbackCIServer:
    """Minimal read-only GitHub-style CI stand-in on 127.0.0.1:0."""

    def __init__(self):
        self._server = None
        self._thread = None

    def base_url(self):
        return f"http://127.0.0.1:{self._server.server_port}"

    def __enter__(self):
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/repos/acme/widget":
                    status, ctype, extra, body = (
                        200,
                        "application/json",
                        [("X-OAuth-Scopes", "actions:read, metadata:read")],
                        json.dumps({
                            "full_name": "acme/widget",
                            "permissions": {"pull": True, "push": False, "admin": False, "maintain": False},
                        }),
                    )
                elif self.path.startswith("/repos/acme/widget/actions/runs?branch=main"):
                    status, ctype, extra, body = (
                        200,
                        "application/json",
                        [],
                        json.dumps({
                            "workflow_runs": [{
                                "id": 9001,
                                "status": "completed",
                                "conclusion": "failure",
                                "head_branch": "main",
                            }]
                        }),
                    )
                elif self.path == "/repos/acme/widget/actions/runs/9001/jobs?per_page=50":
                    status, ctype, extra, body = (
                        200,
                        "application/json",
                        [],
                        json.dumps({
                            "jobs": [{
                                "id": 502,
                                "name": "unit-tests",
                                "status": "completed",
                                "conclusion": "failure",
                                "steps": [{"name": "Run cargo test", "conclusion": "failure"}],
                            }]
                        }),
                    )
                elif self.path == "/repos/acme/widget/actions/jobs/502/logs":
                    status, ctype, extra, body = (
                        200,
                        "text/plain; charset=utf-8",
                        [],
                        "test ok_one ... ok\nFAILED test_alpha\nerror[E0308]: mismatched types\n",
                    )
                else:
                    status, ctype, extra, body = 404, "text/plain", [], f"not found: {self.path}"
                data = body.encode()
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                for k, v in extra:
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(data)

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


def start_throwaway_tmux(tmux_dir, log_path):
    tmux_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(tmux_dir, 0o700)
    sock = tmux_dir / "tmux.sock"
    capture = tmux_dir / "capture.bin"
    env = dict(os.environ)
    env.pop("TMUX", None)
    with log_path.open("ab") as log:
        proc = subprocess.Popen(
            ["tmux", "-f", "/dev/null", "-S", str(sock), "-D"],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=log,
            start_new_session=True,
        )
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError("throwaway tmux exited early")
        if sock.exists():
            break
        time.sleep(0.05)
    if not sock.exists():
        stop_proc(proc)
        raise RuntimeError("timed out waiting for throwaway tmux socket")

    pane = subprocess.run(
        [
            "tmux", "-N", "-S", str(sock), "new-session", "-d", "-P", "-F", "#{pane_id}",
            "/bin/sh", "-c", 'stty raw -echo; exec /usr/bin/dd bs=1 of="$1" status=none',
            "doc-relay-fixture", str(capture),
        ],
        env=env,
        text=True,
        capture_output=True,
        check=True,
        timeout=15,
    ).stdout.strip()

    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if capture.is_file():
            cur = subprocess.run(
                ["tmux", "-N", "-S", str(sock), "display-message", "-p", "-t", pane, "#{pane_current_command}"],
                env=env,
                text=True,
                capture_output=True,
                check=True,
                timeout=10,
            ).stdout.strip()
            if cur == "dd":
                return proc, sock, pane, capture
        time.sleep(0.05)
    stop_throwaway_tmux(proc, sock)
    raise RuntimeError("timed out waiting for tmux dd capture pane")


def stop_throwaway_tmux(proc, sock):
    subprocess.run(
        ["tmux", "-N", "-S", str(sock), "kill-server"],
        env={"PATH": "/usr/local/bin:/usr/bin:/bin"},
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=5,
    )
    stop_proc(proc)


def cmd_run_container(docs_root, adapters_dir, work_dir):
    os.umask(0o077)
    docs_root = Path(docs_root)
    work_dir = Path(work_dir)
    results = []
    overall_rc = 0

    with LoopbackCIServer() as ci_server:
        for rel in PAGES:
            slug = Path(rel).stem
            text = (docs_root / rel).read_text()
            check_page_text(text, rel)
            cases, notest = parse_blocks(text, rel)

            page_dir = work_dir / slug
            page_dir.mkdir(parents=True, exist_ok=True)
            home = page_dir / "state"
            user = page_dir / "user"
            project = page_dir / "project"
            tmp = page_dir / "tmp"
            for d in (home, user, project, tmp):
                d.mkdir(parents=True, exist_ok=True)

            blocks_dir = page_dir / "blocks"
            blocks_dir.mkdir(exist_ok=True)
            driver_lines = ["#!/usr/bin/env bash", "set -euo pipefail"]
            for idx, case in enumerate(cases):
                blk_path = blocks_dir / f"block_{idx}.sh"
                blk_path.write_text(case["script"] + "\n")
                out_path = blocks_dir / f"out_{idx}.txt"
                driver_lines.append(f'printf "%s\\n" "{idx}" > "{blocks_dir}/current_block"')
                driver_lines.append(f'source "{blk_path}" > "{out_path}"')
            driver_lines.append(f'printf "done\\n" > "{blocks_dir}/current_block"')
            driver = blocks_dir / "driver.sh"
            driver.write_text("\n".join(driver_lines) + "\n")

            daemon_log = page_dir / "daemon.log"
            tmux_log = page_dir / "tmux.log"
            daemon = None
            tmux_proc = None
            tmux_sock = None
            page_ok = True
            failure = None
            try:
                tmux_proc, tmux_sock, pane_id, capture = start_throwaway_tmux(page_dir / "tmux", tmux_log)
                env = dict(
                    os.environ,
                    HOME=str(user),
                    OXIDEPM_HOME=str(home),
                    XDG_CONFIG_HOME=str(user / ".config"),
                    TMPDIR=str(tmp),
                    ADAPTERS_DIR=str(adapters_dir),
                    CI_BASE_URL=ci_server.base_url(),
                    OXIDEPM_RELAY_TMUX_SOCKET=str(tmux_sock),
                    RELAY_PANE=pane_id,
                    RELAY_CAPTURE=str(capture),
                )
                for drop in ("OXIDEPM_SOCKET", "OXIDEPM_ACTOR", "OXIDEPM_TEST_LANDLOCK_ABI", "TMUX"):
                    env.pop(drop, None)

                daemon = start_daemon(home, project, env, daemon_log)
                proc = subprocess.run(
                    ["bash", str(driver)],
                    cwd=project,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    text=True,
                    capture_output=True,
                    timeout=180,
                )
                if proc.returncode != 0:
                    cur = (blocks_dir / "current_block").read_text().strip() if (blocks_dir / "current_block").exists() else "?"
                    err_tail = (proc.stderr or proc.stdout).strip().splitlines()[-8:]
                    failure = f"block {cur} exited {proc.returncode}: {' | '.join(err_tail)}"
                    page_ok = False
                else:
                    for idx, case in enumerate(cases):
                        actual = (blocks_dir / f"out_{idx}.txt").read_text()
                        if not match_expect(case["expect"], actual):
                            failure = (
                                f"block {idx} (line {case['line']}) output mismatch: "
                                f"expected={case['expect']!r} actual={actual!r}"
                            )
                            page_ok = False
                            break
            except Exception as err:
                failure = str(err)
                page_ok = False
            finally:
                if daemon is not None:
                    stop_proc(daemon)
                if tmux_proc is not None and tmux_sock is not None:
                    stop_throwaway_tmux(tmux_proc, tmux_sock)

            if page_ok:
                print(f"PASS {rel} ({len(cases)} test blocks, {notest} notest)", flush=True)
                results.append({"page": rel, "status": "pass", "test_blocks": len(cases), "notest_blocks": notest})
            else:
                print(f"FAIL {rel}: {failure}", flush=True)
                if daemon_log.exists():
                    print(daemon_log.read_text(errors="replace")[-2000:], file=sys.stderr)
                results.append({"page": rel, "status": "fail", "error": failure, "test_blocks": len(cases), "notest_blocks": notest})
                overall_rc = 1

    (work_dir / "doc-test-wp5-results.json").write_text(json.dumps({"pages": results}, indent=2) + "\n")
    return overall_rc


if __name__ == "__main__":
    mode = sys.argv[1]
    if mode == "selftest":
        sys.exit(cmd_selftest(sys.argv[2]))
    if mode == "run":
        sys.exit(cmd_run_container(sys.argv[2], sys.argv[3], sys.argv[4]))
    sys.exit(f"unknown mode: {mode}")
PY
}

if "$selftest"; then
    [[ $# == 0 ]] || usage
    bash -n "$root/scripts/doc-test-wp5.sh"
    run_python_helper selftest "$root"
    exit $?
fi

[[ $# == 2 ]] || usage

lane=${OXIDEPM_DOCKER_LANE:-sx51}
if ! (LC_ALL=C; [[ $lane =~ ^[a-z0-9][a-z0-9-]*$ ]]); then
    echo 'OXIDEPM_DOCKER_LANE must start with a lowercase letter or digit and contain only lowercase letters, digits and hyphens.' >&2
    exit 2
fi
if [[ $(id -u) == 0 ]]; then
    echo 'Run doc-test-wp5 as an unprivileged user with Docker access.' >&2
    exit 2
fi

bash -n "$root/scripts/doc-test-wp5.sh"
run_python_helper selftest "$root" >/dev/null

core=$(cd -- "$root/../oxidepm" && pwd -P)
umask 077
mkdir -p -- "$1" "$2"
work=$(mktemp -d "$(cd -- "$1" && pwd -P)/doc-test-wp5.XXXXXXXX")
target=$(cd -- "$2" && pwd -P)
core_target=${OXIDEPM_CORE_TARGET_DIR:-$target/core}
mkdir -p -- "$core_target"
core_target=$(cd -- "$core_target" && pwd -P)
if [[ $core_target == "$target" ]]; then
    echo 'Use different Cargo target directories for core and adapters.' >&2
    exit 2
fi
context=$(mktemp -d "$target/doc-test-wp5-context.XXXXXXXX")
suffix=$(printf '%s' "${work##*.}" | LC_ALL=C tr '[:upper:]' '[:lower:]')
export CARGO_BUILD_JOBS=8 CARGO_INCREMENTAL=0
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo} RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
if command -v setfacl >/dev/null; then
    setfacl -k "$work" "$context"
fi

container_id=
images=()
remove_container() {
    if [[ -z $container_id ]]; then
        return 0
    fi
    docker stop --time 15 "$container_id" >/dev/null || return
    docker rm "$container_id" >/dev/null || return
    container_id=
}

cleanup() {
    local rc=$?
    trap - EXIT
    if ! remove_container; then rc=1; fi
    for image_id in "${images[@]}"; do
        if ! docker image rm "$image_id" >/dev/null 2>&1; then rc=1; fi
    done
    rm -rf -- "$context"
    exit "$rc"
}

build_image() {
    local stage=$1
    image="oxd-$lane-$suffix-$stage-amd64"
    local iid="$work/$stage.iid"
    docker build --platform linux/amd64 --target "$stage" --tag "$image" \
        --iidfile "$iid" --label "oxidepm.lane=$lane" --label "oxidepm.run=$image" \
        --build-arg TARGETARCH=amd64 --build-arg CROSS_COMPILE=false \
        -f "$context/oxidepm-adapters/scripts/container-wp5-test.Dockerfile" "$context" || return
    images+=("$(cat "$iid")")
}

run_container() {
    local timeout_secs=$1 phase=$2 network=$3 rc=0
    shift 3
    if [[ -n $container_id ]]; then
        echo 'The previous doc-test container has not been removed.' >&2
        return 1
    fi
    container_id=$(docker create --platform linux/amd64 \
        --name "oxd-$lane-$suffix-$phase" --label "oxidepm.lane=$lane" \
        --init --network "$network" --user "$(id -u):$(id -g)" "$@") || return
    if [[ $phase == compile ]] && [[ -n ${OXIDEPM_CONTAINER_CARGO_LOCK:-} ]]; then
        flock -o "$OXIDEPM_CONTAINER_CARGO_LOCK" \
            timeout --kill-after=15s "$timeout_secs" docker start --attach "$container_id" || rc=$?
    else
        timeout --kill-after=15s "$timeout_secs" docker start --attach "$container_id" || rc=$?
    fi
    if [[ $(docker inspect --format '{{.State.Running}}' "$container_id") == false ]]; then
        local exit_code
        exit_code=$(docker inspect --format '{{.State.ExitCode}}' "$container_id") || return
        if [[ $rc == 0 ]]; then rc=$exit_code; fi
    elif [[ $rc == 0 ]]; then
        rc=1
    fi
    remove_container || return
    return "$rc"
}

prepare_context() {
    mkdir -p "$context/oxidepm" "$context/oxidepm-adapters" "$context/cargo" || return
    (cd "$core" && git ls-files -z | tar --null -T - -cf - | tar -xf - -C "$context/oxidepm") || return
    (cd "$root" && git ls-files -z | tar --null -T - -cf - | tar -xf - -C "$context/oxidepm-adapters") || return
    if (cd "$root" && cargo vendor --locked --offline --sync "$core/Cargo.toml" "$context/vendor") \
        > "$context/cargo/config.toml" 2> "$work/vendor.log"; then
        sed -i 's|^directory = .*|directory = "/sources/vendor"|' "$context/cargo/config.toml" || return
        offline=true
        compile_network=none
    else
        rm -rf -- "$context/vendor" "$context/cargo/config.toml" || return
        echo 'Local Cargo sources are incomplete. The build will fetch the locked dependencies.'
    fi
}

compile_bins() {
    local toolchain_image=$1
    local bin_dir="$context/bin-amd64"
    local scratch="$context/cargo-amd64"
    mkdir -p "$bin_dir" "$scratch" "$work/build"/{home,tmp} || return
    run_container 5400 compile "$compile_network" \
        --mount "type=bind,src=$context,dst=/sources,readonly" \
        --mount "type=bind,src=$target,dst=/targets/adapters" \
        --mount "type=bind,src=$core_target,dst=/targets/core" \
        --mount "type=bind,src=$bin_dir,dst=/out-bin" \
        --mount "type=bind,src=$scratch,dst=/scratch-cargo" \
        --mount "type=bind,src=$work/build,dst=/build-work" \
        --env HOME=/build-work/home --env TMPDIR=/build-work/tmp --env CARGO_HOME=/scratch-cargo \
        --env "CARGO_NET_OFFLINE=$offline" --env CARGO_BUILD_JOBS=8 --env CARGO_INCREMENTAL=0 \
        --entrypoint bash "$toolchain_image" -euc '
            if [ -f /sources/cargo/config.toml ]; then
                cp /sources/cargo/config.toml "$CARGO_HOME/config.toml"
            fi
            triple=x86_64-unknown-linux-gnu
            export CARGO_TARGET_DIR=/targets/core
            cd /sources/oxidepm
            cargo build --locked --release --target "$triple" \
                --bin oxidepm --bin oxidepmd --bin oxidepm-sandbox
            install -m 0755 -t /out-bin "$CARGO_TARGET_DIR/$triple/release/"{oxidepm,oxidepmd,oxidepm-sandbox}
            export CARGO_TARGET_DIR=/targets/adapters
            cd /sources/oxidepm-adapters
            cargo build --locked --release --target "$triple" \
                --bin oxidepm-secrets --bin oxidepm-repo \
                --bin oxidepm-privilege-rules --bin oxidepm-relay
            install -m 0755 -t /out-bin "$CARGO_TARGET_DIR/$triple/release/"{oxidepm-secrets,oxidepm-repo,oxidepm-privilege-rules,oxidepm-relay}
        '
}

package_local_adapters() {
    local bin_dir="$context/bin-amd64"
    local out_dir="$context/adapters-amd64"
    mkdir -p "$out_dir" || return
    : > "$out_dir/SHA256SUMS"
    local name manifest exe kind stage archive digest
    for name in secrets repo privilege-rules relay; do
        manifest="$context/oxidepm-adapters/$name/manifest.json"
        exe=$(jq -r '.exec' "$manifest")
        kind=$(jq -r '.kind' "$manifest")
        stage="$context/pkg-$name"
        mkdir -p "$stage" || return
        install -m 0644 "$manifest" "$stage/manifest.json" || return
        install -m 0755 "$bin_dir/$exe" "$stage/$exe" || return
        archive="$out_dir/$name.tar.gz"
        tar --format=gnu -czf "$archive" -C "$stage" manifest.json "$exe" || return
        digest=$(sha256sum "$archive")
        printf '%s\n' "${digest%% *}" > "$out_dir/$name.sha256"
        printf '%s  %s.tar.gz\n' "${digest%% *}" "$name" >> "$out_dir/SHA256SUMS"
        printf '%s\n' "$kind" > "$out_dir/$name.kind"
        if [[ $name == repo ]]; then
            install -m 0644 "$manifest" "$out_dir/repo.manifest.json" || return
        fi
        rm -rf -- "$stage"
    done
    chmod -R a+rX "$bin_dir" "$out_dir"
}

main() {
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    local offline=false compile_network=bridge image toolchain_image rc=0
    local adapters_commit core_commit
    adapters_commit=$(git -C "$root" rev-parse HEAD) || return
    core_commit=$(git -C "$core" rev-parse HEAD) || return

    echo "Results: $work/results.log"
    printf 'Adapters commit: %s\n' "$adapters_commit"
    printf 'Core commit: %s\n' "$core_commit"

    if [[ $(uname -m) != x86_64 || $(docker info --format '{{.Architecture}}') != x86_64 ]]; then
        echo 'A native x86_64 host and Docker engine are required.' >&2
        return 1
    fi
    if ! prepare_context; then
        echo 'Could not prepare the Docker build context.' >&2
        return 1
    fi
    if ! build_image toolchain > "$work/toolchain.log" 2>&1; then
        echo "Toolchain image build failed. See $work/toolchain.log." >&2
        return 1
    fi
    toolchain_image=$image

    echo 'Building release binaries for doc-test-wp5'
    if ! compile_bins "$toolchain_image" > "$work/build.log" 2>&1; then
        echo "Release build failed. See $work/build.log." >&2
        return 1
    fi
    if ! package_local_adapters; then
        echo 'Adapter packaging failed.' >&2
        return 1
    fi
    if ! build_image runtime > "$work/runtime-image.log" 2>&1; then
        echo "Runtime image build failed. See $work/runtime-image.log." >&2
        return 1
    fi

    awk '/<<'\''PY'\''$/{flag=1;next}/^PY$/{flag=0}flag' "$root/scripts/doc-test-wp5.sh" > "$work/doc-test-wp5-runner.py"
    chmod 0644 "$work/doc-test-wp5-runner.py"
    mkdir -p "$work/pages"
    chmod -R a+rX "$context/oxidepm-adapters/docs"

    echo 'Running WP5 recipe command blocks in container'
    run_container 600 replay none \
        --mount "type=bind,src=$context/oxidepm-adapters,dst=/docs-src,readonly" \
        --mount "type=bind,src=$work/doc-test-wp5-runner.py,dst=/doc-runner.py,readonly" \
        --mount "type=bind,src=$work/pages,dst=/proof-work" \
        --entrypoint python3 "$image" /doc-runner.py run /docs-src /proof-adapters /proof-work || rc=$?

    if [[ -f $work/pages/doc-test-wp5-results.json ]]; then
        cp -f "$work/pages/doc-test-wp5-results.json" "$work/doc-test-wp5-results.json"
    fi
    return "$rc"
}

main 2>&1 | tee "$work/results.log"
