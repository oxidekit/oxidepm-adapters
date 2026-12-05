use std::io;
use std::time::{Duration, Instant};

use oxidepm_adapter_runs_kit::approval::HostCall;
use serde_json::{json, Value};

use crate::plan::{reply_error, snapshots, GateMode, Instance, Snapshot};

#[derive(Debug)]
pub(crate) struct RestartFailure {
    pub error: io::Error,
    pub refused: bool,
}

impl From<io::Error> for RestartFailure {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            refused: false,
        }
    }
}

pub(crate) fn restart(
    host: &dyn HostCall,
    instance: &Instance,
    deadline: Instant,
    mut sleep: impl FnMut(Duration) -> io::Result<()>,
) -> Result<(), RestartFailure> {
    const RETRY: Duration = Duration::from_secs(15);
    loop {
        crate::check_stop()?;
        let response = host
            .request(restart_request(instance.id))
            .map_err(|error| RestartFailure {
                error,
                refused: false,
            })?;
        if response["type"] == "error" {
            if response["code"] == "E_RATE_LIMITED" && Instant::now() + RETRY < deadline {
                sleep(RETRY)?;
                if Instant::now() < deadline {
                    continue;
                }
            }
            return Err(RestartFailure {
                error: reply_error(&response),
                refused: true,
            });
        }
        if let Some([item]) = response["items"].as_array().map(Vec::as_slice) {
            if response["type"] == "restarted"
                && item["id"] == instance.id
                && item["name"] == instance.app
            {
                if item["result"]["outcome"] == "ok"
                    && item["result"]["changed"] == true
                    && response["count"] == 1
                {
                    return Ok(());
                }
                if item["result"]["outcome"] == "err" {
                    return Err(RestartFailure {
                        error: reply_error(&item["result"]),
                        refused: false,
                    });
                }
            }
        }
        return Err(RestartFailure {
            error: io::Error::other("daemon did not confirm the restart"),
            refused: false,
        });
    }
}

fn restart_request(id: u32) -> Value {
    json!({"type": "restart", "selector": {"by": "id", "value": id}})
}

struct Gate {
    deadline: Instant,
    restarts: u32,
    mode: GateMode,
    stable: Duration,
    since: Option<Instant>,
}

impl Gate {
    fn observe(&mut self, snapshot: &Snapshot, now: Instant) -> io::Result<bool> {
        if now >= self.deadline {
            return Err(timeout());
        }
        if snapshot.restarts != self.restarts {
            return Err(io::Error::other(
                "restart count changed during the health gate",
            ));
        }
        if matches!(snapshot.state.as_str(), "errored" | "unhealthy" | "backoff") {
            return Err(io::Error::other(format!("app is {}", snapshot.state)));
        }
        let healthy = snapshot.health.last_check_at.is_some() && snapshot.health.healthy;
        if snapshot.state == "running" && (self.mode == GateMode::ProcessOnly || healthy) {
            let since = self.since.get_or_insert(now);
            return Ok(now.duration_since(*since) >= self.stable);
        }
        self.since = None;
        Ok(false)
    }
}

pub(crate) fn sample(host: &dyn HostCall, instance: &Instance) -> io::Result<Snapshot> {
    snapshots(host)?
        .into_iter()
        .find(|row| row.id == instance.id && row.name == instance.app)
        .ok_or_else(|| io::Error::other("app disappeared during the upgrade"))
}

pub(crate) fn wait(
    host: &dyn HostCall,
    instance: &Instance,
    first: Snapshot,
    deadline: Instant,
    stable_secs: u64,
) -> io::Result<()> {
    let mut gate = Gate {
        deadline,
        restarts: first.restarts,
        mode: instance.gate,
        stable: Duration::from_secs(stable_secs),
        since: None,
    };
    let mut snapshot = first;
    loop {
        crate::check_stop()?;
        if gate.observe(&snapshot, Instant::now())? {
            return Ok(());
        }
        pause(Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())))?;
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        snapshot = sample(host, instance)?;
    }
}

pub(crate) fn pause(duration: Duration) -> io::Result<()> {
    let until = Instant::now() + duration;
    loop {
        crate::check_stop()?;
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

fn timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "app did not stabilize before the health gate timed out",
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;
    use crate::plan::{snapshot_request, Health};

    const RETRY: Duration = Duration::from_secs(15);

    #[test]
    fn engine_builds_only_restart_and_snapshot_requests() {
        assert_eq!(
            restart_request(7),
            json!({"type":"restart", "selector":{"by":"id", "value":7}})
        );
        assert_eq!(snapshot_request(), json!({"type":"status_snapshot"}));
    }

    fn instance() -> Instance {
        Instance {
            app: "worker".into(),
            target: "worker".into(),
            artifact: "artifact".into(),
            old_sha256: "old".into(),
            skipped: false,
            gate: GateMode::ProcessOnly,
            id: 7,
        }
    }

    struct Host {
        replies: RefCell<VecDeque<Value>>,
        seen: RefCell<Vec<Value>>,
    }

    impl Host {
        fn new(replies: impl IntoIterator<Item = Value>) -> Self {
            Self {
                replies: RefCell::new(replies.into_iter().collect()),
                seen: RefCell::default(),
            }
        }
    }

    impl HostCall for Host {
        fn request(&self, request: Value) -> io::Result<Value> {
            self.seen.borrow_mut().push(request);
            Ok(self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("scripted reply"))
        }
    }

    fn limit() -> Value {
        json!({"type":"error", "code":"E_RATE_LIMITED", "message":"wait"})
    }

    #[test]
    fn restart_retries_rate_limits_at_fifteen_second_intervals() {
        let host = Host::new([
            limit(),
            limit(),
            json!({
                "type":"restarted", "count":1,
                "items":[{"id":7,"name":"worker","result":{"outcome":"ok","changed":true}}]
            }),
        ]);
        let mut waits = Vec::new();
        restart(&host, &instance(), Instant::now() + RETRY * 3, |wait| {
            waits.push(wait);
            Ok(())
        })
        .unwrap();
        assert_eq!(waits, [RETRY, RETRY]);
        assert_eq!(
            *host.seen.borrow(),
            [restart_request(7), restart_request(7), restart_request(7)]
        );
    }

    #[test]
    fn restart_does_not_retry_a_protection_refusal_or_wait_past_the_deadline() {
        let host = Host::new([limit()]);
        let error = restart(&host, &instance(), Instant::now() + RETRY / 2, |_| {
            panic!("out of time")
        })
        .unwrap_err();
        assert!(error.refused);
        assert!(error.error.to_string().contains("E_RATE_LIMITED"));
        let host = Host::new([json!({"type":"error","code":"E_PROTECTED","message":"protected"})]);
        let error = restart(&host, &instance(), Instant::now() + RETRY * 2, |_| {
            panic!("protected")
        })
        .unwrap_err();
        assert!(error.refused);
        assert!(error.error.to_string().contains("E_PROTECTED"));
    }

    fn sample(state: &str, restarts: u32, checked: Option<bool>) -> Snapshot {
        Snapshot {
            id: 7,
            name: "worker".into(),
            state: state.into(),
            restarts,
            pid: Some(123),
            health: Health {
                healthy: checked == Some(true),
                last_check_at: checked.map(|_| "check".into()),
            },
        }
    }

    fn gate(mode: GateMode) -> Gate {
        Gate {
            deadline: Instant::now() + Duration::from_secs(20),
            restarts: 2,
            mode,
            stable: Duration::from_secs(2),
            since: None,
        }
    }

    #[test]
    fn process_gate_requires_an_unbroken_stability_window() {
        let start = Instant::now();
        let mut gate = gate(GateMode::ProcessOnly);
        let tick = Duration::from_secs(1);
        assert!(!gate.observe(&sample("running", 2, None), start).unwrap());
        assert!(!gate
            .observe(&sample("starting", 2, None), start + tick)
            .unwrap());
        assert!(!gate
            .observe(&sample("running", 2, None), start + tick * 2)
            .unwrap());
        assert!(!gate
            .observe(&sample("running", 2, None), start + tick * 3)
            .unwrap());
        assert!(gate
            .observe(&sample("running", 2, None), start + tick * 4)
            .unwrap());
    }

    #[test]
    fn health_gate_requires_a_completed_healthy_check() {
        let start = Instant::now();
        let mut gate = gate(GateMode::Health);
        let tick = Duration::from_secs(1);
        assert!(!gate.observe(&sample("running", 2, None), start).unwrap());
        assert!(!gate
            .observe(&sample("running", 2, Some(true)), start + tick)
            .unwrap());
        assert!(!gate
            .observe(&sample("running", 2, Some(false)), start + tick * 2)
            .unwrap());
        assert!(!gate
            .observe(&sample("running", 2, Some(true)), start + tick * 3)
            .unwrap());
        assert!(gate
            .observe(&sample("running", 2, Some(true)), start + tick * 5)
            .unwrap());
    }

    #[test]
    fn gate_times_out_even_if_the_last_sample_is_running() {
        let mut gate = gate(GateMode::ProcessOnly);
        let error = gate
            .observe(&sample("running", 2, None), gate.deadline)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn gate_fails_on_a_restart_or_bad_state() {
        for sample in [
            sample("running", 3, None),
            sample("errored", 2, None),
            sample("unhealthy", 2, None),
            sample("backoff", 2, None),
        ] {
            assert!(gate(GateMode::ProcessOnly)
                .observe(&sample, Instant::now())
                .is_err());
        }
    }
}
