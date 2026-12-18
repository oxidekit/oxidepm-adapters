use std::future::pending;
use std::io;
use std::path::{Path, PathBuf};

use oxidepm_adapter_proto::messages::EventParams;
use oxidepm_adapter_sentinel::config::Config;
use oxidepm_adapter_sentinel::dbus;
use oxidepm_adapter_sentinel::delta::{Engine, Reading, Severity, Subject};
use oxidepm_adapter_sentinel::rules::keyring::{self, History, State, Unknown};
use oxidepm_adapter_sentinel::rules::logpat::LogRules;
use oxidepm_adapter_sentinel::store::Store;
use oxidepm_runtime_testkit::{wait_for, Env};
use oxidepm_time::Timestamp;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixSocket, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[allow(dead_code)]
mod support;

#[path = "support/fake_bus.rs"]
mod fake_bus;

const CONFIG: &str =
    "poll_interval_secs = 1\ndebounce_ms = 0\nrate_limit_secs = 0\n[rules.keyring]\nenabled = true\ninterval_secs = 10\n";

struct Bus {
    dir: tempfile::TempDir,
    state: watch::Sender<fake_bus::State>,
    task: JoinHandle<io::Result<()>>,
}

impl Bus {
    fn start(state: fake_bus::State) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("bus")).unwrap();
        let (state, receive) = watch::channel(state);
        let task = tokio::spawn(fake_bus::serve(listener, receive));
        Self { dir, state, task }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("bus")
    }

    async fn probe(&self) -> State {
        keyring::probe(Some(&self.path())).await
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn fake_state(running: bool, has_default_collection: bool, locked: bool) -> fake_bus::State {
    fake_bus::State {
        running,
        has_default_collection,
        locked,
    }
}

#[tokio::test]
async fn locked_unlocked_and_absent_fake_buses_give_three_states() {
    for (fixture, expected, item_value) in [
        (fake_state(true, true, true), State::Locked, Some(1)),
        (fake_state(true, true, false), State::Unlocked, None),
        (fake_state(false, false, false), State::Absent, Some(2)),
    ] {
        let bus = Bus::start(fixture);
        let state = bus.probe().await;
        assert_eq!(state, expected);
        let observation = History::default().record(state, 42).observation().unwrap();
        assert_eq!(observation.key.kind, "keyring");
        assert_eq!(
            observation.key.subject,
            Subject::Host("secret-service".into())
        );
        assert_eq!(
            observation
                .sample
                .as_ref()
                .and_then(|sample| sample.value.numeric()),
            item_value
        );
        if let Some(sample) = observation.sample {
            assert_eq!(sample.severity, Severity::Warning);
            assert_eq!(sample.evidence_ids, ["probe:keyring:42"]);
        }
    }
}

#[tokio::test]
async fn no_default_collection_is_absent() {
    let bus = Bus::start(fake_state(true, false, false));
    assert_eq!(bus.probe().await, State::Absent);
}

#[tokio::test]
async fn a_stopped_service_after_running_says_it_stopped() {
    for locked in [false, true] {
        let bus = Bus::start(fake_state(true, true, locked));
        let mut history = History::default();
        assert_eq!(history.record(bus.probe().await, 42).detail, None);
        bus.state.send_replace(fake_state(false, false, false));
        let absent = history.record(bus.probe().await, 43);
        assert_eq!(absent.state, State::Absent);
        let sample = absent.observation().unwrap().sample.unwrap();
        assert_eq!(sample.detail.as_deref(), Some("the Secret Service stopped"));
        assert_eq!(sample.value, Reading::Value(2));
        assert_eq!(history.record(bus.probe().await, 44).detail, None);
    }
}

#[tokio::test]
async fn refused_connection_timeout_and_garbage_frames_are_unknown_not_locked() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("bus");
    let socket = UnixSocket::new_stream().unwrap();
    // A concurrent fork can retain a listener until exec. A socket that never listened
    // refuses connections even if another process temporarily holds its descriptor.
    socket.bind(&path).unwrap();
    assert_eq!(
        keyring::probe(Some(&path)).await,
        State::Unknown(Unknown::Error(io::ErrorKind::ConnectionRefused))
    );

    async fn fake_hello(path: &Path, reply: Option<&[u8]>) -> State {
        let listener = UnixListener::bind(path).unwrap();
        let answer = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            dbus::read_auth_line(&mut stream).await.unwrap();
            stream
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .await
                .unwrap();
            assert_eq!(dbus::read_auth_line(&mut stream).await.unwrap(), b"BEGIN");
            let call = dbus::read_frame(&mut stream).await.unwrap();
            assert_eq!(call.call().unwrap().member, "Hello");
            if let Some(reply) = reply {
                stream.write_all(reply).await.unwrap();
            }
            pending::<()>().await;
        };
        tokio::select! {
            state = keyring::probe(Some(path)) => state,
            () = answer => unreachable!(),
        }
    }
    assert_eq!(
        fake_hello(&scratch.path().join("stall"), None).await,
        State::Unknown(Unknown::Error(io::ErrorKind::TimedOut))
    );
    assert_eq!(
        fake_hello(&scratch.path().join("garbage"), Some(&[b'?'; 16])).await,
        State::Unknown(Unknown::Error(io::ErrorKind::InvalidData))
    );
}

#[tokio::test]
async fn a_reset_before_authentication_is_unknown() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("bus");
    let listener = UnixListener::bind(&path).unwrap();
    let reset = async {
        let (stream, _) = listener.accept().await.unwrap();
        // Close with unread authentication bytes, before sending any bus reply.
        while rustix::io::ioctl_fionread(&stream).unwrap() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        drop(stream);
        pending::<()>().await;
    };
    let state = tokio::select! {
        state = keyring::probe(Some(&path)) => state,
        () = reset => unreachable!(),
    };
    assert_eq!(
        state,
        State::Unknown(Unknown::Error(io::ErrorKind::ConnectionReset))
    );
}

#[tokio::test]
async fn oversized_and_truncated_frames_are_rejected() {
    async fn read_error(bytes: &[u8]) -> io::ErrorKind {
        let (mut reply, mut client) = UnixStream::pair().unwrap();
        reply.write_all(bytes).await.unwrap();
        reply.shutdown().await.unwrap();
        dbus::read_frame(&mut client).await.err().unwrap().kind()
    }

    let reply = dbus::encode_reply(2, 1, dbus::Reply::VariantBool(true)).unwrap();
    for size_field in [4, 12] {
        let mut oversized = reply[..16].to_vec();
        oversized[size_field..size_field + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(read_error(&oversized).await, io::ErrorKind::InvalidData);
    }
    assert_eq!(read_error(&reply[..8]).await, io::ErrorKind::UnexpectedEof);
    assert_eq!(
        read_error(&reply[..reply.len() - 1]).await,
        io::ErrorKind::UnexpectedEof
    );

    let mut call = dbus::encode_call(1, "Hello", None).unwrap();
    call[20..24].copy_from_slice(&1000_u32.to_le_bytes());
    let (mut peer, mut client) = UnixStream::pair().unwrap();
    peer.write_all(&call).await.unwrap();
    let frame = dbus::read_frame(&mut client).await.unwrap();
    assert_eq!(
        frame.call().err().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
}

const OTHER_MEMBERS: &[&str] = &[
    "GetSecret",
    "GetSecrets",
    "SearchItems",
    "Unlock",
    "Lock",
    "CreateItem",
    "CreateCollection",
    "SetSecret",
    "Delete",
    "OpenSession",
    "CreateSession",
    "Prompt",
    "secret-tool",
];

#[test]
fn encode_call_refuses_every_member_outside_the_list() {
    for member in OTHER_MEMBERS.iter().copied().chain([
        "",
        "GetAll",
        "Introspect",
        "hello",
        "Hello\0",
        "org.freedesktop.DBus.Get",
    ]) {
        assert_eq!(
            dbus::encode_call(1, member, None).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{member:?}"
        );
    }
    for (member, path) in [
        ("Hello", None),
        ("NameHasOwner", None),
        ("ReadAlias", None),
        ("Get", Some("/collection")),
    ] {
        assert!(dbus::encode_call(1, member, path).is_ok(), "{member}");
    }
    assert!(dbus::encode_call(1, "Get", Some("collection")).is_err());
    assert!(dbus::encode_call(1, "Hello", Some("/different")).is_err());
}

#[tokio::test]
async fn unset_variable_is_unknown_and_never_alerts() {
    let reading = History::default().record(keyring::probe(None).await, 42);
    assert_eq!(reading.state, State::Unknown(Unknown::BusNotConfigured));
    assert_eq!(reading.state.as_str(), "unknown");
    assert_eq!(reading.detail.as_deref(), Some("bus not configured"));
    assert_eq!(reading.evidence_id, "probe:keyring:42");
    assert!(reading.observation().is_none());

    let mut engine = Engine::default();
    let policy = Config::parse("debounce_ms = 0").unwrap().policy();
    let mut history = History::default();
    history
        .record(State::Locked, 43)
        .observation()
        .unwrap()
        .apply(&mut engine, 43, policy);
    assert_eq!(engine.due(43, policy).len(), 1);
    assert!(history
        .record(keyring::probe(None).await, 44)
        .observation()
        .is_none());
    assert!(engine.due(44, policy).is_empty());

    let scratch = tempfile::tempdir().unwrap();
    let (env, fingerprint) = daemon_at(&scratch.path().join("bus"), false);
    if support::enable(&env, &fingerprint, &[]) {
        let status = support::result(&env, &["status"]).unwrap();
        assert_eq!(status["keyring"]["value"], "unknown");
        assert_eq!(status["keyring"]["detail"], "bus not configured");
        let text = env.cli_raw(&["sentinel", "status"]);
        assert!(text.stdout.contains("unknown (bus not configured)"));
        assert_eq!(support::result(&env, &["items"]).unwrap(), json!([]));
        assert_eq!(support::result(&env, &["sent"]).unwrap(), json!([]));
    }
}

#[test]
fn disabled_by_default() {
    let config = Config::parse("[rules.keyring]").unwrap();
    assert!(!Config::default().rules.keyring.enabled);
    assert!(!config.rules.keyring.enabled);
    assert_eq!(config.rules.keyring.interval_secs, 60);
    assert!(Config::parse("[rules.keyring]\ninterval_secs = 9").is_err());
    assert!(Config::parse("[rules.keyring]\ninterval_secs = 10").is_ok());
    assert!(Config::parse("[rules.keyring]\nunknown = true").is_err());
}

#[test]
fn no_secret_api_is_called() {
    for source in [
        include_str!("../src/dbus.rs"),
        include_str!("../src/rules/keyring.rs"),
    ] {
        let tokens: Vec<_> = source
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .collect();
        for member in OTHER_MEMBERS {
            assert!(!tokens.contains(member), "{member}");
        }
        for token in tokens {
            let lower = token.to_ascii_lowercase();
            assert!(
                ![
                    "password",
                    "passwd",
                    "passphrase",
                    "credential",
                    "secret_tool"
                ]
                .iter()
                .any(|word| lower.contains(word)),
                "{token}"
            );
        }
    }
}

fn daemon_at(path: &Path, configured: bool) -> (Env, String) {
    // Direct the daemon's sandbox self-test to the fixture as well.
    let address = format!("unix:path={}", path.display());
    let mut vars = vec![("DBUS_SESSION_BUS_ADDRESS", address.as_str())];
    if configured {
        vars.push((keyring::BUS_ENV, path.to_str().unwrap()));
    }
    let env = Env::bare(&vars);
    let fingerprint = support::import(&env, CONFIG);
    (env, fingerprint)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_reports_keyring_health_and_clears_the_warning() {
    let bus = Bus::start(fake_state(true, true, true));
    let (env, fingerprint) = daemon_at(&bus.path(), true);
    if !support::enable(&env, &fingerprint, &[]) {
        return;
    }
    let status = support::result(&env, &["status"]).unwrap();
    assert_eq!(status["keyring"]["value"], "locked", "{status}");
    let items = support::result(&env, &["items"]).unwrap();
    assert_eq!(items.as_array().unwrap().len(), 1, "{items}");
    assert_eq!(items[0]["kind"], "keyring");
    assert_eq!(items[0]["value"], 1);
    for entry in [&status["keyring"], &items[0]] {
        let evidence = entry["evidence_ids"][0].as_str().unwrap();
        assert!(evidence.starts_with("probe:keyring:"), "{entry}");
    }
    let text = env.cli_raw(&["sentinel", "items"]);
    assert!(text.stdout.contains("Warning  locked"), "{}", text.all());

    bus.state.send_replace(fake_state(true, true, false));
    assert!(wait_for(20, || {
        support::result(&env, &["status"])
            .is_some_and(|status| status["keyring"]["value"] == "unlocked")
    }));
    assert_eq!(support::result(&env, &["items"]).unwrap(), json!([]));
}

#[tokio::test]
async fn an_unconnectable_bus_reports_unknown_without_an_item() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("bus");
    let socket = UnixSocket::new_stream().unwrap();
    socket.bind(&path).unwrap();
    let (env, fingerprint) = daemon_at(&path, true);
    if !support::enable(&env, &fingerprint, &[]) {
        return;
    }
    let status = support::result(&env, &["status"]).unwrap();
    assert_eq!(status["keyring"]["value"], "unknown", "{status}");
    assert_eq!(status["keyring"]["detail"], "ConnectionRefused");
    assert_eq!(support::result(&env, &["items"]).unwrap(), json!([]));
    assert_eq!(support::result(&env, &["sent"]).unwrap(), json!([]));
}

#[test]
fn keyring_prompt_pack_rule_is_off_by_default_and_matches_when_on() {
    let disabled = Config::parse("[log_pack.keyring_prompt]\napps = ['forge']\n");
    let enabled = Config::parse("[log_pack.keyring_prompt]\nenabled = true\napps = ['forge']\n")
        .expect("configure the keyring prompt rule");
    let mut disabled = LogRules::new(&disabled.unwrap()).unwrap();
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(state.path()).unwrap();
    let now = 1_800_000_000_000;
    for (index, phrase) in [
        "unlock the keyring",
        "Failed to unlock",
        "locked keyring",
        "Cannot autolaunch D-Bus",
    ]
    .into_iter()
    .enumerate()
    {
        let seq = index + 1;
        let event = || -> EventParams {
            let at = Timestamp::from_unix_millis(now as i64).unwrap();
            serde_json::from_value(json!({
                "seq": seq, "at": at, "family": "log", "kind": "lines",
                "app": {"id": 7, "name": "forge"},
                "data": {"lines": [{
                    "seq": seq, "ts": at, "line": format!("{phrase}: private text"),
                    "stream": "stdout", "level": "unknown", "untrusted": true
                }]}
            }))
            .unwrap()
        };
        assert!(disabled.batch(event(), now).is_empty());
        let hits = LogRules::new(&enabled).unwrap().batch(event(), now);
        assert_eq!(hits.len(), 1, "{phrase}");
        assert_eq!(hits[0].key.kind, "log_pattern:keyring-prompt");
        store.write_log_evidence(&hits[0].evidence).unwrap();
        let evidence = serde_json::to_value(&hits[0].evidence[0]).unwrap();
        assert_eq!(evidence["snippet"], "Keyring prompt [redacted]");
    }
}
