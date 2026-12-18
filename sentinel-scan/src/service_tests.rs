use std::fs::{self, File};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc as thread_channel;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::*;

const WATCHDOG: Duration = Duration::from_secs(10);

struct Barrier {
    entered: oneshot::Sender<()>,
    release: thread_channel::Receiver<()>,
}

struct Gate {
    passes: AtomicUsize,
    paused: AtomicBool,
    pause_on: usize,
    barrier: Mutex<Option<Barrier>>,
}

struct PausedReader {
    inner: Confined,
    gate: Arc<Gate>,
}

impl Opener for PausedReader {
    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn open_dir(&self, path: &Path) -> io::Result<File> {
        self.inner.open_dir(path)
    }

    fn open_file(&self, path: &Path) -> io::Result<File> {
        if path == Path::new(".git/config") {
            let pass = self.gate.passes.fetch_add(1, Ordering::Relaxed) + 1;
            if pass == self.gate.pause_on {
                let barrier = self.gate.barrier.lock().unwrap().take().unwrap();
                self.gate.paused.store(true, Ordering::Relaxed);
                let _ = barrier.entered.send(());
                let released = barrier.release.recv_timeout(WATCHDOG).is_ok();
                self.gate.paused.store(false, Ordering::Relaxed);
                if !released {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }
        self.inner.open_file(path)
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    gate: Arc<Gate>,
    entered: oneshot::Receiver<()>,
    release: thread_channel::Sender<()>,
    runner: Runner<PausedReader>,
}

impl Fixture {
    fn new(pause_on: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let root = dir.path().join("repo");
        fs::create_dir(&state).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(
            root.join(".git/config"),
            "[core]\nrepositoryformatversion = 0\n",
        )
        .unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let config = Config::parse(&format!(
            "poll_interval_secs = 3600\n[[repos]]\nlabel = 'fixture'\npath = {:?}\n",
            root.to_str().unwrap()
        ))
        .unwrap();
        let (entered_tx, entered) = oneshot::channel();
        let (release, release_rx) = thread_channel::channel();
        let gate = Arc::new(Gate {
            passes: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
            pause_on,
            barrier: Mutex::new(Some(Barrier {
                entered: entered_tx,
                release: release_rx,
            })),
        });
        let reader_gate = Arc::clone(&gate);
        let scanner = Scanner::open_with(&state, &config, now_ms(), move |path| {
            Ok(PausedReader {
                inner: Confined::open(path)?,
                gate: Arc::clone(&reader_gate),
            })
        })
        .unwrap();
        let runner = Runner {
            scanner,
            interval: config.poll_interval_secs,
        };
        Self {
            dir,
            gate,
            entered,
            release,
            runner,
        }
    }
}

async fn start_session(
    path: &Path,
    runner: Runner<PausedReader>,
) -> (BufReader<UnixStream>, JoinHandle<Exit>, Arc<Worker>) {
    let socket = path.join("protocol.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let state = path.join("state");
    let (started, worker) = oneshot::channel();
    let session = tokio::spawn(async move {
        oxidepm_adapter_sdk::run_session_on(
            &socket,
            "fixture",
            "sentinel-scan",
            env!("CARGO_PKG_VERSION"),
            |_, _| {
                let service = ScanService::start(state, runner);
                assert!(started
                    .send(Arc::clone(service.worker.as_ref().unwrap()))
                    .is_ok());
                service
            },
        )
        .await
    });
    let (stream, _) = timeout(WATCHDOG, listener.accept()).await.unwrap().unwrap();
    let mut peer = BufReader::new(stream);
    assert_eq!(line(&mut peer).await["token"], "fixture");
    send(
        &mut peer,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocols": [1],
            "host": {"name": "oxidepmd", "version": "0.1.0"},
            "adapter": {"name": "sentinel-scan", "version": "0.1.0"},
            "kind": "service",
            "grant": {"level": "read", "scope": "opted-in"},
            "paths": {"state": state_path(path)},
            "limits": {"max_line": 262144, "max_in_flight": 32, "event_queue": 1024}
        }}),
    )
    .await;
    assert_eq!(reply(&mut peer, 1).await["result"]["name"], "sentinel-scan");
    (peer, session, worker.await.unwrap())
}

fn state_path(path: &Path) -> PathBuf {
    path.join("state")
}

async fn send(peer: &mut BufReader<UnixStream>, frame: Value) {
    peer.write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
}

async fn line(peer: &mut BufReader<UnixStream>) -> Value {
    let mut text = String::new();
    assert_ne!(
        timeout(WATCHDOG, peer.read_line(&mut text))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    serde_json::from_str(&text).unwrap()
}

async fn reply(peer: &mut BufReader<UnixStream>, id: u64) -> Value {
    loop {
        let frame = line(peer).await;
        if frame["id"] == id {
            return frame;
        }
        assert!(frame.get("id").is_none(), "unexpected protocol response");
    }
}

async fn request(peer: &mut BufReader<UnixStream>, id: u64, method: &str, params: Value) -> Value {
    send(
        peer,
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await;
    reply(peer, id).await
}

fn command(verb: &str, dry_run: bool) -> Value {
    json!({
        "verb": "sentinel-scan",
        "argv": [verb],
        "cwd": "/",
        "actor": {"class": "human", "label": "fixture"},
        "dry_run": dry_run
    })
}

#[tokio::test]
async fn protocol_replies_while_a_repository_read_is_paused() {
    let Fixture {
        dir,
        gate,
        entered,
        release,
        runner,
    } = Fixture::new(1);
    let (mut peer, session, worker) = start_session(dir.path(), runner).await;
    timeout(WATCHDOG, entered).await.unwrap().unwrap();
    assert_eq!(request(&mut peer, 2, "ping", json!({})).await["id"], 2);
    let status = request(&mut peer, 3, "command.invoke", command("status", false)).await;
    assert!(
        gate.paused.load(Ordering::Relaxed),
        "protocol waited for the paused repository read"
    );
    assert_eq!(status["result"]["result"]["scan_active"], true);
    assert_eq!(status["result"]["result"]["scanned"], 0);
    let dry = request(&mut peer, 4, "command.invoke", command("scan-now", true)).await;
    assert_eq!(dry["result"]["result"]["dry_run"], true);
    assert_eq!(worker.queued(), 0);
    assert_eq!(gate.passes.load(Ordering::Relaxed), 1);
    invoke(&mut peer, 5, "scan-now").await;
    invoke(&mut peer, 6, "scan-now").await;
    wait_for(|| worker.waiters() == 2).await;
    send(
        &mut peer,
        json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": 5}}),
    )
    .await;
    wait_for(|| worker.waiters() == 1).await;
    release.send(()).unwrap();
    let done = reply(&mut peer, 6).await;
    assert_eq!(done["result"]["exit_code"], 0);
    assert_eq!(done["result"]["result"]["scanned"], 1);
    assert!(done["result"]["result"]["refused"]
        .as_array()
        .unwrap()
        .is_empty());
    let status = request(&mut peer, 7, "command.invoke", command("status", false)).await;
    assert_eq!(status["result"]["result"]["scan_active"], false);
    assert_eq!(status["result"]["result"]["scanned"], 1);
    assert_eq!(gate.passes.load(Ordering::Relaxed), 1);
    assert_eq!(request(&mut peer, 8, "shutdown", json!({})).await["id"], 8);
    assert!(matches!(session.await.unwrap(), Exit::Clean));
}

async fn invoke(peer: &mut BufReader<UnixStream>, id: u64, verb: &str) {
    send(
        peer,
        json!({"jsonrpc": "2.0", "id": id, "method": "command.invoke", "params": command(verb, false)}),
    )
    .await;
}

async fn wait_for(mut ready: impl FnMut() -> bool) {
    timeout(WATCHDOG, async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shutdown_preserves_the_last_completed_checkpoint() {
    let Fixture {
        dir,
        gate,
        entered,
        release,
        runner,
    } = Fixture::new(2);
    let (mut peer, session, worker) = start_session(dir.path(), runner).await;
    wait_for(|| worker.snapshot().report.is_some()).await;
    let state = dir.path().join("state");
    let paths = ["repos.json", "scanned.json", "items.json"].map(|name| state.join(name));
    let checkpoint = paths.each_ref().map(|path| fs::read(path).ok());
    assert!(checkpoint[0].is_some() && checkpoint[1].is_some());
    let git = dir.path().join("repo/.git");
    fs::write(
        git.join("config"),
        "[remote \"origin\"]\nurl = https://example.invalid/repo\n",
    )
    .unwrap();
    fs::create_dir_all(git.join("logs")).unwrap();
    fs::write(
        git.join("logs/HEAD"),
        format!(
            "{} {} Fixture <fixture@example.invalid> 1 +0000\tfetch\n",
            "0".repeat(40),
            "1".repeat(40)
        ),
    )
    .unwrap();

    let mut scan = worker.scan().unwrap();
    timeout(WATCHDOG, entered).await.unwrap().unwrap();
    assert_eq!(gate.passes.load(Ordering::Relaxed), 2);
    send(
        &mut peer,
        json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {}}),
    )
    .await;
    wait_for(|| worker.stopping()).await;
    assert!(gate.paused.load(Ordering::Relaxed));
    release.send(()).unwrap();
    assert_eq!(reply(&mut peer, 2).await["id"], 2);
    assert!(matches!(session.await.unwrap(), Exit::Clean));
    scan.changed().await.unwrap();
    assert!(matches!(&*scan.borrow(), Some(Err(ScanError::Stopping))));
    assert_eq!(paths.each_ref().map(|path| fs::read(path).ok()), checkpoint);
}

#[tokio::test]
async fn a_rotated_reflog_reports_a_gap_until_coverage_resumes() {
    use std::io::Write;

    let Fixture { dir, runner, .. } = Fixture::new(0);
    let git = dir.path().join("repo/.git");
    fs::write(
        git.join("config"),
        "[remote \"origin\"]\nurl = https://example.invalid/repo\n",
    )
    .unwrap();
    let path = git.join("logs/refs/remotes/origin/main");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = |message: &str| {
        format!(
            "{} {} Fixture <fixture@example.invalid> 1 +0000\t{message}",
            "0".repeat(40),
            "1".repeat(40)
        )
    };
    fs::write(&path, format!("{}\n", record("fetch"))).unwrap();
    let (mut peer, session, worker) = start_session(dir.path(), runner).await;
    wait_for(|| worker.snapshot().report.is_some()).await;

    let first = request(&mut peer, 2, "command.invoke", command("status", false)).await;

    fs::write(&path, record("rotation")).unwrap();
    let gap = json!({"fixture": "saved reflog position unavailable"});
    for id in [3, 4] {
        let partial = request(&mut peer, id, "command.invoke", command("scan-now", false)).await;
        assert_eq!(partial["result"]["result"]["reflog_gaps"], gap);
    }

    fs::write(&path, format!("{}\n", record("rotation"))).unwrap();
    let rebased = request(&mut peer, 5, "command.invoke", command("scan-now", false)).await;
    assert_eq!(rebased["result"]["result"]["reflog_gaps"], gap);
    let status = request(&mut peer, 6, "command.invoke", command("status", false)).await;
    assert_eq!(status["result"]["result"]["reflog_gaps"], gap);
    assert_eq!(first["result"]["result"]["reflog_gaps"], json!({}));
    let items = request(&mut peer, 7, "command.invoke", command("items", false)).await;
    let items = items["result"]["result"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kind"], "repo_reflog_gap");
    assert_eq!(items[0]["subject"], "fixture");

    let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(log, "{}", record("update by push")).unwrap();
    let resumed = request(&mut peer, 8, "command.invoke", command("scan-now", false)).await;
    assert_eq!(resumed["result"]["result"]["reflog_gaps"], json!({}));
    let items = request(&mut peer, 9, "command.invoke", command("items", false)).await;
    let items = items["result"]["result"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items
        .iter()
        .any(|item| item["kind"] == "repo_push" && item["subject"] == "fixture/origin"));
    assert!(items
        .iter()
        .any(|item| item["kind"] == "repo_reflog_gap" && item["subject"] == "fixture"));

    assert_eq!(
        request(&mut peer, 10, "shutdown", json!({})).await["id"],
        10
    );
    assert!(matches!(session.await.unwrap(), Exit::Clean));

    let config = Config::parse(&format!(
        "[[repos]]\nlabel = 'fixture'\npath = {:?}\n",
        dir.path().join("repo").to_str().unwrap()
    ))
    .unwrap();
    let mut scanner = Scanner::open(&state_path(dir.path()), &config, now_ms()).unwrap();
    let prior = scanner
        .store()
        .engine()
        .items()
        .map(|(item, _)| item)
        .find(|item| item.key.kind == "repo_push")
        .unwrap();
    let time = prior.last_seen;
    let records_before = scanner.store().records().len();
    scanner.scan(now_ms() + 1000).unwrap();
    assert_eq!(scanner.store().records().len(), records_before);
    let item = scanner
        .store()
        .engine()
        .items()
        .map(|(item, _)| item)
        .find(|item| item.key.kind == "repo_push")
        .unwrap();
    assert_eq!(item.sample.value.numeric(), Some(1));
    assert_eq!(item.last_seen, time);
    assert!(scanner
        .store()
        .engine()
        .items()
        .any(|(item, _)| item.key.kind == "repo_reflog_gap"));
}
