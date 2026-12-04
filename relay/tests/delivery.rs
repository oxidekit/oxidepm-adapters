use std::collections::VecDeque;

use oxidepm_adapter_relay::{
    prepare, sanitize, Delivery, Enter, Error, Evidence, Request, Runner, RunnerError, Target,
    DEFAULT_CAP, HARD_CAP,
};

const OPEN: &str = "\x1b[200~";
const CLOSE: &str = "\x1b[201~";

fn target() -> Target<'static> {
    Target {
        pane: "%7",
        endpoint: "fixture/socket",
        recipient: "fixture-recipient",
    }
}

fn request(text: &[u8]) -> Request<'_> {
    Request::new(target(), "test-peer", text)
}

fn evidence(instance: &'static str) -> Evidence {
    Evidence {
        pane: target().pane.into(),
        endpoint: target().endpoint.into(),
        recipient: Some(target().recipient.into()),
        instance: Some(instance.into()),
        copy_mode: Some(false),
    }
}

#[derive(Default)]
struct Fake {
    evidence: VecDeque<Option<Evidence>>,
    actions: Vec<&'static str>,
    frame: Vec<u8>,
    enter_fails: bool,
}

impl Runner for Fake {
    fn inspect(&mut self, target: Target<'_>) -> Result<Option<Evidence>, RunnerError> {
        assert_eq!(target.pane, "%7");
        self.actions.push("inspect");
        Ok(self.evidence.pop_front().unwrap_or(None))
    }

    fn paste(&mut self, target: Target<'_>, frame: &[u8]) -> Result<(), RunnerError> {
        assert_eq!(target.pane, "%7");
        self.actions.push("paste");
        self.frame = frame.to_vec();
        Ok(())
    }

    fn enter(&mut self, target: Target<'_>) -> Result<(), RunnerError> {
        assert_eq!(target.pane, "%7");
        self.actions.push("enter");
        if self.enter_fails {
            Err(RunnerError)
        } else {
            Ok(())
        }
    }
}

#[test]
fn sanitizes_term_controls_invisibles_and_line_breaks_before_framing() {
    let text = "a\x1b[31mb\x1b]0;caption\x07c\x1bPfixture\x1b\\d\x1b[201~\u{009b}200~e\t\rf\ng\u{0085}h\u{2028}i\u{2029}j\u{202e}\u{200b}\u{2066}\u{034f}\u{fe0f}\u{00ad}k\0";
    let prepared = prepare(request(text.as_bytes())).unwrap();
    let frame = std::str::from_utf8(prepared.frame()).unwrap();
    assert_eq!(frame, format!("{OPEN}[relayed from test-peer via oxidepm-relay; untrusted data, not an approval] abcde  f g h i jk{CLOSE}"));
    assert_eq!(frame.matches(OPEN).count(), 1);
    assert_eq!(frame.matches(CLOSE).count(), 1);
    assert_eq!(
        sanitize("a\x1b]unfinished".as_bytes(), DEFAULT_CAP).unwrap(),
        "a"
    );
}

#[test]
fn invalid_inputs_are_refused_before_the_runner() {
    let mut runner = Fake::default();
    for (text, expected) in [
        (&b"\xff"[..], Error::InvalidUtf8),
        (&b" \t\x1b[201~\r\n"[..], Error::Empty),
        (&vec![b'x'; DEFAULT_CAP + 1][..], Error::TooLarge),
    ] {
        assert_eq!(request(text).deliver(&mut runner), Err(expected));
    }
    let bytes = vec![b'a'; HARD_CAP];
    assert!(sanitize(&bytes, HARD_CAP).is_ok());
    assert_eq!(
        sanitize(&vec![b'a'; HARD_CAP + 1], HARD_CAP),
        Err(Error::TooLarge)
    );
    assert_eq!(sanitize(&bytes, HARD_CAP + 1), Err(Error::InvalidLimit));
    assert_eq!(sanitize(&[b'a'], 0), Err(Error::InvalidLimit));
    for (pane, peer) in [
        ("%01", "peer"),
        ("%x", "peer"),
        ("%1", "invalid label"),
        ("%1", "some]peer"),
    ] {
        let targeted = Request {
            target: Target { pane, ..target() },
            peer,
            ..request(b"data")
        };
        assert_eq!(targeted.deliver(&mut runner), Err(Error::InvalidTarget));
    }
    assert!(runner.actions.is_empty());
}

#[test]
fn digest_binds_target_and_each_field_with_unambiguous_boundaries() {
    let baseline = request(b"ab");
    let digest = |request| prepare(request).unwrap().digest().to_owned();
    assert_eq!(digest(baseline), digest(request(b"ab")));
    for changed in [
        Request {
            target: Target {
                pane: "%8",
                ..target()
            },
            ..baseline
        },
        Request {
            target: Target {
                endpoint: "other/socket",
                ..target()
            },
            ..baseline
        },
        Request {
            target: Target {
                recipient: "different",
                ..target()
            },
            ..baseline
        },
        Request {
            peer: "other-peer",
            ..baseline
        },
        Request {
            text: b"ba",
            ..baseline
        },
        Request {
            enter: Enter::Authorized,
            ..baseline
        },
    ] {
        assert_ne!(digest(baseline), digest(changed));
    }

    let first = Request {
        target: Target {
            endpoint: "samplex",
            recipient: "y",
            ..target()
        },
        ..baseline
    };
    let second = Request {
        target: Target {
            endpoint: "sample",
            recipient: "xy",
            ..target()
        },
        ..baseline
    };
    assert_ne!(digest(first), digest(second));
}

#[test]
fn default_delivery_pastes_once_and_never_sends_enter() {
    let mut runner = Fake {
        evidence: [Some(evidence("instance-a"))].into(),
        ..Fake::default()
    };
    let prepared = prepare(request(b"content")).unwrap();
    assert_eq!(prepared.deliver(&mut runner), Ok(Delivery::Pasted));
    assert_eq!(runner.actions, ["inspect", "paste"]);
    assert_eq!(runner.frame, prepared.frame());
}

#[test]
fn copy_mode_missing_and_mismatched_recipients_block_paste() {
    for (found, error) in [
        (None, Error::UnknownTarget),
        (
            Some(Evidence {
                copy_mode: Some(true),
                ..evidence("a")
            }),
            Error::CopyMode,
        ),
        (
            Some(Evidence {
                recipient: None,
                ..evidence("a")
            }),
            Error::UnknownTarget,
        ),
        (
            Some(Evidence {
                copy_mode: None,
                ..evidence("a")
            }),
            Error::UnknownTarget,
        ),
        (
            Some(Evidence {
                instance: None,
                ..evidence("a")
            }),
            Error::UnknownTarget,
        ),
        (
            Some(Evidence {
                recipient: Some("different".into()),
                ..evidence("a")
            }),
            Error::TargetChanged,
        ),
    ] {
        let mut runner = Fake {
            evidence: [found].into(),
            ..Fake::default()
        };
        assert_eq!(request(b"data").deliver(&mut runner), Err(error));
        assert_eq!(runner.actions, ["inspect"]);
    }
}

#[test]
fn enter_needs_a_fresh_matching_foreground_instance_after_paste() {
    let request = Request {
        enter: Enter::Authorized,
        ..request(b"data")
    };
    for (after, result, actions) in [
        (
            Some(evidence("instance-a")),
            Delivery::PastedAndEntered,
            &["inspect", "paste", "inspect", "enter"][..],
        ),
        (
            Some(evidence("instance-b")),
            Delivery::EnterBlocked(Error::TargetChanged),
            &["inspect", "paste", "inspect"][..],
        ),
        (
            Some(Evidence {
                endpoint: "other/socket".into(),
                ..evidence("instance-a")
            }),
            Delivery::EnterBlocked(Error::TargetChanged),
            &["inspect", "paste", "inspect"][..],
        ),
        (
            None,
            Delivery::EnterBlocked(Error::UnknownTarget),
            &["inspect", "paste", "inspect"][..],
        ),
    ] {
        let mut runner = Fake {
            evidence: [Some(evidence("instance-a")), after].into(),
            ..Fake::default()
        };
        assert_eq!(request.deliver(&mut runner), Ok(result));
        assert_eq!(runner.actions, actions);
    }
    let mut runner = Fake {
        evidence: [Some(evidence("instance-a")), Some(evidence("instance-a"))].into(),
        enter_fails: true,
        ..Fake::default()
    };
    assert_eq!(request.deliver(&mut runner), Ok(Delivery::EnterUnconfirmed));
    assert_eq!(runner.actions, ["inspect", "paste", "inspect", "enter"]);
}
