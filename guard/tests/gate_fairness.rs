use std::collections::BTreeMap;
use std::slice::from_ref;

use chrono::{DateTime, Utc};
use oxidepm_adapter_guard::config::Config;
use oxidepm_adapter_guard::gate::{Change, Env, Gate, Outcome, ProjectCaps, Request, TicketState};

fn now(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_900_000_000 + seconds, 0).unwrap()
}

fn config(settings: &str) -> Config {
    Config::parse(&format!(
        "[gate]\n{settings}\n[slot_rules.build]\nmin_slots = 0\nmax_slots = 4\n[slot_rules.cook]\nmin_slots = 0\nmax_slots = 4\n"
    ))
    .unwrap()
}

fn request(project: &str, weight: u32) -> Request {
    Request {
        project: project.to_owned(),
        class: "build".to_owned(),
        weight,
        tags: Vec::new(),
        lane: None,
        label: String::new(),
        log_path: None,
        lease_seconds: None,
        retry: None,
        mutex: None,
    }
}

fn env(slots: &BTreeMap<String, u32>) -> Env<'_> {
    static CAPS: std::sync::LazyLock<ProjectCaps<'static>> =
        std::sync::LazyLock::new(ProjectCaps::default);
    Env {
        project_caps: &CAPS,
        slots,
        frozen: false,
        hold_reason: &|_| None,
        lane_hold_reason: &|_| None,
    }
}

fn grants(changes: Vec<Change>) -> Vec<String> {
    changes
        .into_iter()
        .filter_map(|change| match change {
            Change::Granted(ticket) => Some(ticket.id),
            Change::Finished(_) | Change::QueueReasonChanged { .. } => None,
        })
        .collect()
}

fn simulate(settings: &str) -> i64 {
    let mut gate = Gate::new(&config(settings));
    let slots = BTreeMap::from([("build".to_owned(), 4)]);
    let env = env(&slots);

    for _ in 0..20 {
        gate.submit(request("a", 1), now(0), &env).unwrap();
        gate.submit(request("b", 1), now(0), &env).unwrap();
    }

    let mut running: Vec<(DateTime<Utc>, String, String)> = Vec::new();
    let mut finished = BTreeMap::from([("a".to_owned(), 0), ("b".to_owned(), 0)]);
    let mut minority_waits = Vec::new();
    let mut finish_times = BTreeMap::new();
    for second in 0..=720 {
        let time = now(second);
        for (_, id, project) in running.extract_if(.., |(due, _, _)| *due <= time) {
            gate.release(&id, Some(0), time).unwrap();
            if let Some(count) = finished.get_mut(&project) {
                *count += 1;
                finish_times.insert(project, time);
            }
        }
        if second == 300 {
            for _ in 0..3 {
                gate.submit(request("c", 1), time, &env).unwrap();
            }
        }
        for change in gate.tick(time, &env) {
            let Change::Granted(ticket) = change else {
                panic!("a completed job should have released its lease");
            };
            if ticket.project == "c" {
                minority_waits.push((time - ticket.created_at).num_seconds());
            }
            running.push((now(second + 60), ticket.id, ticket.project));
        }
        assert!((i32::abs_diff(finished["a"], finished["b"])) <= 1);
    }

    assert_eq!(finished["a"], 20);
    assert_eq!(finished["b"], 20);
    assert!((finish_times["a"] - finish_times["b"]).num_seconds().abs() <= 60);
    assert!(running.is_empty());
    assert!(gate.snapshot().queued.is_empty());
    assert_eq!(minority_waits.len(), 3);
    *minority_waits.iter().max().unwrap()
}

#[test]
fn fairness_simulation_gives_a_minority_project_a_bounded_wait() {
    // The per-slot penalty must cover the older projects' 300-second head start.
    assert!(simulate("aging_seconds_per_slot = 360") <= 2 * 60 + 1);
}

#[test]
fn default_fairness_counts_each_tickets_time_in_the_queue() {
    assert_eq!(simulate(""), 300);
}

#[test]
fn crashed_holder_slot_is_reclaimed_at_the_lease() {
    let config = config("lease_seconds = 10");
    let mut gate = Gate::new(&config);
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let env = env(&slots);
    let first = gate.submit(request("a", 1), now(0), &env).unwrap().id;
    let second = gate.submit(request("b", 1), now(0), &env).unwrap().id;
    assert_eq!(grants(gate.tick(now(0), &env)), from_ref(&first));
    assert!(gate.tick(now(9), &env).is_empty());
    assert_eq!(
        gate.renew(&first, 1, now(10)).unwrap_err().code(),
        "E_GUARD_GATE_STATE"
    );
    assert_eq!(
        gate.release(&first, Some(0), now(10)).unwrap_err().code(),
        "E_GUARD_GATE_STATE"
    );

    let changes = gate.tick(now(10), &env);
    let [Change::Finished(expired), Change::Granted(granted)] = changes.as_slice() else {
        panic!("expected a lease expiry followed by a grant");
    };
    assert_eq!(expired.id, first);
    assert_eq!(expired.state, TicketState::Done);
    assert_eq!(expired.finished_at, Some(now(10)));
    assert_eq!(expired.outcome, Some(Outcome::LeaseExpired));
    assert_eq!(granted.id, second);
    assert!(gate.tick(now(10), &env).is_empty());
}

#[test]
fn weights_fill_slots_exactly() {
    let mut gate = Gate::new(&config(""));
    let mut slots = BTreeMap::from([("build".to_owned(), 4)]);
    let heavy = gate
        .submit(request("a", 3), now(0), &env(&slots))
        .unwrap()
        .id;
    let next = gate
        .submit(request("b", 2), now(0), &env(&slots))
        .unwrap()
        .id;
    let light = gate
        .submit(request("c", 1), now(0), &env(&slots))
        .unwrap()
        .id;
    assert_eq!(
        grants(gate.tick(now(0), &env(&slots))),
        [heavy.clone(), light]
    );
    assert_eq!(
        gate.snapshot()
            .running
            .iter()
            .map(|ticket| ticket.weight)
            .sum::<u32>(),
        4
    );

    slots.insert("build".to_owned(), 2);
    assert!(gate.tick(now(1), &env(&slots)).is_empty());
    assert_eq!(gate.snapshot().running.len(), 2);
    gate.release(&heavy, None, now(2)).unwrap();
    assert!(gate.tick(now(2), &env(&slots)).is_empty());
    slots.insert("build".to_owned(), 3);
    assert_eq!(grants(gate.tick(now(3), &env(&slots))), [next]);
}

#[test]
fn zero_slots_and_freeze_grant_nothing() {
    let mut gate = Gate::new(&config("lease_seconds = 1"));
    let mut slots = BTreeMap::from([("build".to_owned(), 0)]);
    let first = gate
        .submit(request("a", 1), now(0), &env(&slots))
        .unwrap()
        .id;
    assert!(gate.tick(now(0), &env(&slots)).is_empty());

    slots.insert("build".to_owned(), 1);
    let frozen = Env {
        frozen: true,
        ..env(&slots)
    };
    assert_eq!(
        gate.tick(now(1), &frozen),
        [Change::QueueReasonChanged {
            id: first.clone(),
            reason: Some("machine_frozen".to_owned()),
        }]
    );
    assert_eq!(
        gate.snapshot().queued[0].reason.as_deref(),
        Some("machine_frozen")
    );

    assert_eq!(grants(gate.tick(now(1), &env(&slots))), [first]);
    gate.submit(request("b", 1), now(1), &env(&slots)).unwrap();
    assert!(
        matches!(gate.tick(now(2), &frozen).as_slice(), [Change::Finished(ticket), Change::QueueReasonChanged { .. }] if ticket.outcome == Some(Outcome::LeaseExpired))
    );
    assert_eq!(gate.snapshot().queued.len(), 1);
    assert!(gate.snapshot().running.is_empty());
}

#[test]
fn held_ticket_does_not_block_others() {
    let mut gate = Gate::new(&config("starvation_seconds = 1"));
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let held_env = Env {
        hold_reason: &|ticket| {
            ticket
                .tags
                .iter()
                .any(|tag| tag == "agent:build")
                .then(|| "maintenance".to_owned())
        },
        ..env(&slots)
    };
    let mut held = request("a", 1);
    held.tags.push("agent:build".to_owned());
    let held = gate.submit(held, now(0), &held_env).unwrap().id;
    let ready = gate.submit(request("b", 1), now(5), &held_env).unwrap().id;
    assert_eq!(grants(gate.tick(now(5), &held_env)), from_ref(&ready));
    assert_eq!(
        gate.snapshot().queued[0].reason.as_deref(),
        Some("held: maintenance")
    );
    gate.release(&ready, None, now(6)).unwrap();
    assert_eq!(grants(gate.tick(now(6), &env(&slots))), [held]);
}

#[test]
fn starved_ticket_reserves_the_pool() {
    let mut gate = Gate::new(&config("starvation_seconds = 5"));
    let slots = BTreeMap::from([("build".to_owned(), 3), ("cook".to_owned(), 1)]);
    let env = env(&slots);
    let active = gate.submit(request("a", 2), now(0), &env).unwrap().id;
    gate.tick(now(0), &env);
    let reserved = gate.submit(request("b", 3), now(0), &env).unwrap().id;
    let younger = gate.submit(request("c", 1), now(1), &env).unwrap().id;
    let mut other = request("c", 1);
    other.class = "cook".to_owned();
    let other = gate.submit(other, now(5), &env).unwrap().id;
    assert_eq!(grants(gate.tick(now(6), &env)), [other]);
    gate.release(&active, None, now(7)).unwrap();
    assert_eq!(grants(gate.tick(now(7), &env)), from_ref(&reserved));
    gate.release(&reserved, None, now(8)).unwrap();
    assert_eq!(grants(gate.tick(now(8), &env)), [younger]);
}

#[test]
fn a_ticket_can_backfill_at_the_starvation_threshold() {
    let mut gate = Gate::new(&config("starvation_seconds = 5"));
    let slots = BTreeMap::from([("build".to_owned(), 2)]);
    let env = env(&slots);
    gate.submit(request("a", 1), now(0), &env).unwrap();
    gate.tick(now(0), &env);
    gate.submit(request("b", 2), now(0), &env).unwrap();
    let light = gate.submit(request("c", 1), now(1), &env).unwrap().id;
    assert_eq!(grants(gate.tick(now(5), &env)), [light]);
}

#[test]
fn queue_limits_refuse_with_named_errors() {
    let mut gate = Gate::new(&config("max_queue = 2\nmax_queue_per_project = 1"));
    let slots = BTreeMap::new();
    let env = env(&slots);
    let first = gate.submit(request("a", 4), now(0), &env).unwrap().id;
    let mut unknown = request("a", 1);
    unknown.class = "missing".to_owned();
    assert_eq!(
        gate.submit(unknown, now(0), &env).unwrap_err().code(),
        "E_GUARD_GATE_POOL"
    );
    for weight in [0, 5] {
        assert_eq!(
            gate.submit(request("b", weight), now(0), &env)
                .unwrap_err()
                .code(),
            "E_GUARD_GATE_WEIGHT"
        );
    }
    assert_eq!(
        gate.submit(request("a", 1), now(0), &env)
            .unwrap_err()
            .code(),
        "E_GUARD_GATE_FULL"
    );
    gate.submit(request("b", 1), now(0), &env).unwrap();
    assert_eq!(
        gate.submit(request("c", 1), now(0), &env)
            .unwrap_err()
            .code(),
        "E_GUARD_GATE_FULL"
    );
    assert_eq!(
        gate.release(&first, None, now(0)).unwrap_err().code(),
        "E_GUARD_GATE_STATE"
    );
    assert_eq!(
        gate.cancel("unknown", now(0)).unwrap_err().code(),
        "E_GUARD_GATE_UNKNOWN"
    );

    assert!(
        matches!(gate.cancel(&first, now(1)).unwrap(), Change::Finished(ticket)
        if ticket.outcome == Some(Outcome::Cancelled))
    );
    let replacement = gate.submit(request("a", 1), now(1), &env).unwrap().id;
    assert_eq!(gate.snapshot().queued[1].ticket.seq, 3);
    assert_eq!(&replacement[..22], "t00000000000000000003-");
    assert_eq!(replacement.len(), 30);
    assert!(replacement[22..]
        .bytes()
        .all(|byte| byte.is_ascii_hexdigit()));
}

#[test]
fn request_validates_names_tags_label_path_and_lease() {
    let mut gate = Gate::new(&config(""));
    let slots = BTreeMap::new();
    let env = env(&slots);
    for invalid in [
        Request {
            project: "-invalid".to_owned(),
            ..request("a", 1)
        },
        Request {
            lane: Some("X".repeat(65)),
            ..request("a", 1)
        },
        Request {
            tags: vec!["agent:".to_owned()],
            ..request("a", 1)
        },
        Request {
            label: "é".repeat(33),
            ..request("a", 1)
        },
        Request {
            label: "two\nlines".to_owned(),
            ..request("a", 1)
        },
        Request {
            log_path: Some("relative".to_owned()),
            ..request("a", 1)
        },
        Request {
            log_path: Some(format!("/{}", "x".repeat(512))),
            ..request("a", 1)
        },
        Request {
            lease_seconds: Some(0),
            ..request("a", 1)
        },
        Request {
            lease_seconds: Some(86_401),
            ..request("a", 1)
        },
    ] {
        assert_eq!(
            gate.submit(invalid, now(0), &env).unwrap_err().code(),
            "E_GUARD_GATE_STATE"
        );
    }
    assert!(gate.snapshot().queued.is_empty());
    let valid = Request {
        lane: Some("lane-0".to_owned()),
        tags: vec!["agent:build".to_owned()],
        label: "é".repeat(32),
        log_path: Some(format!("/{}", "x".repeat(511))),
        lease_seconds: Some(86_400),
        ..request(&"A".repeat(64), 1)
    };
    assert!(gate.submit(valid, now(0), &env).is_ok());
}

#[test]
fn renew_is_capped_at_24_hours() {
    let mut gate = Gate::new(&config(""));
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let env = env(&slots);
    let id = gate.submit(request("a", 1), now(0), &env).unwrap().id;
    assert_eq!(
        gate.renew(&id, 1, now(0)).unwrap_err().code(),
        "E_GUARD_GATE_STATE"
    );
    gate.tick(now(10), &env);
    assert_eq!(
        gate.cancel(&id, now(11)).unwrap_err().code(),
        "E_GUARD_GATE_STATE"
    );
    assert_eq!(gate.snapshot().running[0].lease_expires_at, Some(now(7210)));
    assert_eq!(gate.renew(&id, 1, now(100)).unwrap(), now(7210));
    assert_eq!(
        gate.renew(&id, 0, now(100)).unwrap_err().code(),
        "E_GUARD_GATE_STATE"
    );
    assert_eq!(gate.renew(&id, 7200, now(100)).unwrap(), now(7300));
    assert_eq!(gate.renew(&id, 86_400, now(101)).unwrap(), now(86_410));
    assert_eq!(gate.renew(&id, 86_400, now(86_409)).unwrap(), now(86_410));
    assert!(
        matches!(gate.tick(now(86_410), &env).as_slice(), [Change::Finished(ticket)] if ticket.outcome == Some(Outcome::LeaseExpired))
    );
}

#[test]
fn project_weight_counts_running_jobs_in_other_pools() {
    let mut gate = Gate::new(&config(""));
    let slots = BTreeMap::from([("build".to_owned(), 1), ("cook".to_owned(), 4)]);
    let env = env(&slots);
    let mut cook = request("a", 3);
    cook.class = "cook".to_owned();
    let cook = gate.submit(cook, now(0), &env).unwrap().id;
    assert_eq!(grants(gate.tick(now(0), &env)), [cook]);
    gate.submit(request("a", 1), now(1), &env).unwrap();
    let b = gate.submit(request("b", 1), now(1), &env).unwrap().id;
    assert_eq!(grants(gate.tick(now(1), &env)), [b]);
}

#[test]
fn yield_caps_are_checked_again_after_each_cross_pool_grant() {
    let mut gate = Gate::new(&config(""));
    let slots = BTreeMap::from([("build".to_owned(), 4), ("cook".to_owned(), 4)]);
    let caps = ProjectCaps::new([("priority", 3)]);
    let overlay = Env {
        project_caps: &caps,
        ..env(&slots)
    };
    let first = gate
        .submit(request("batch", 2), now(0), &overlay)
        .unwrap()
        .id;
    let mut second = request("batch", 2);
    second.class = "cook".to_owned();
    let second = gate.submit(second, now(0), &overlay).unwrap().id;

    assert_eq!(grants(gate.tick(now(0), &overlay)), [first]);
    assert_eq!(
        gate.snapshot().queued[0].reason.as_deref(),
        Some("yield_for_priority")
    );
    assert_eq!(grants(gate.tick(now(1), &env(&slots))), [second]);
}

#[test]
fn yield_priority_takes_precedence_over_an_ordinary_reservation() {
    let mut gate = Gate::new(&config("starvation_seconds = 1"));
    let slots = BTreeMap::from([("build".to_owned(), 1)]);
    let caps = ProjectCaps::new([("priority", 4)]);
    let overlay = Env {
        project_caps: &caps,
        ..env(&slots)
    };
    let ordinary = gate
        .submit(request("batch", 4), now(0), &overlay)
        .unwrap()
        .id;
    let priority = gate
        .submit(request("priority", 1), now(5), &overlay)
        .unwrap()
        .id;

    assert_eq!(grants(gate.tick(now(5), &overlay)), [priority]);
    assert_eq!(gate.snapshot().queued[0].ticket.id, ordinary);
}
