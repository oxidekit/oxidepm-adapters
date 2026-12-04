use std::time::Duration;

use oxidepm_adapter_repo::{
    check_push_guard, parse_advertisement, Change, GuardReport, Observer, ParseError, PushGuard,
    Status, MAX_ADVERTISEMENT_BYTES, MAX_REFS,
};

fn packet(out: &mut Vec<u8>, data: &str) {
    out.extend(format!("{:04x}{data}", data.len() + 4).bytes());
}

fn advertisement(refs: &[(&str, char)]) -> Vec<u8> {
    let mut out = b"001e# service=git-upload-pack\n0000".to_vec();
    if refs.is_empty() {
        packet(
            &mut out,
            &format!("{} capabilities^{{}}\0ofs-delta\n", "0".repeat(40)),
        );
    }
    for (i, (name, id)) in refs.iter().enumerate() {
        let caps = if i == 0 { "\0ofs-delta" } else { "" };
        packet(
            &mut out,
            &format!("{} {name}{caps}\n", id.to_string().repeat(40)),
        );
    }
    out.extend(b"0000");
    out
}

fn at(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

#[test]
fn rejects_malformed_and_ambiguous_advertisements() {
    let valid = advertisement(&[("refs/heads/main", 'a')]);
    assert!(parse_advertisement(&valid).is_ok());
    let mut trailing = valid.clone();
    trailing.extend(b"0000");
    let mut broken = valid.clone();
    broken[34] = b'g';
    for input in [
        valid[..valid.len() - 1].to_vec(),
        trailing,
        broken,
        advertisement(&[("refs/heads/main", 'z')]),
        advertisement(&[("refs/heads/main", '0')]),
        advertisement(&[("refs/heads/../main", 'a')]),
        advertisement(&[("refs/heads/main", 'a'), ("refs/heads/main/other", 'b')]),
        advertisement(&[("refs/heads/main", 'a'), ("refs/heads/main", 'b')]),
        advertisement(&[("refs/tags/v1^{}", 'b')]),
        advertisement(&[
            ("refs/tags/v1", 'b'),
            ("refs/tags/v1^{}", 'a'),
            ("refs/tags/v1^{}", 'c'),
        ]),
    ] {
        assert_eq!(
            parse_advertisement(&input).unwrap_err(),
            ParseError::Malformed
        );
    }
}

#[test]
fn bounds_bytes_and_ref_count() {
    assert_eq!(
        parse_advertisement(&vec![0; MAX_ADVERTISEMENT_BYTES + 1]).unwrap_err(),
        ParseError::TooLarge
    );
    let names: Vec<_> = (0..=MAX_REFS)
        .map(|i| format!("refs/heads/ref{i}"))
        .collect();
    let refs: Vec<_> = names.iter().map(|name| (name.as_str(), 'a')).collect();
    assert!(parse_advertisement(&advertisement(&refs[..MAX_REFS])).is_ok());
    assert_eq!(
        parse_advertisement(&advertisement(&refs)).unwrap_err(),
        ParseError::TooManyRefs
    );
}

#[test]
fn handles_empty_sha256_and_peeled_advertisements() {
    assert!(parse_advertisement(&advertisement(&[]))
        .unwrap()
        .refs()
        .is_empty());
    let mut out = b"001e# service=git-upload-pack\n0000".to_vec();
    packet(
        &mut out,
        &format!(
            "{} HEAD\0symref=HEAD:refs/heads/main object-format=sha256\n",
            "a".repeat(64)
        ),
    );
    packet(&mut out, &format!("{} refs/heads/main\n", "a".repeat(64)));
    packet(&mut out, &format!("{} refs/tags/v1\n", "b".repeat(64)));
    packet(&mut out, &format!("{} refs/tags/v1^{{}}\n", "c".repeat(64)));
    out.extend(b"0000");
    let snapshot = parse_advertisement(&out).unwrap();
    assert_eq!(snapshot.refs().len(), 2);
    assert_eq!(
        snapshot.refs()["refs/tags/v1"].peeled.as_deref(),
        Some("c".repeat(64).as_str())
    );
}

#[test]
fn stages_and_accepts_snapshots_with_one_finding_per_changed_ref() {
    let mut observer = Observer::new(at(10));
    let before = advertisement(&[("refs/heads/gone", 'a'), ("refs/heads/main", 'a')]);
    let after = advertisement(&[
        ("refs/tags/v1", 'a'),
        ("refs/tags/v1^{}", 'b'),
        ("refs/heads/main", 'b'),
    ]);
    assert!(observer.observe(&before, at(0)).unwrap());
    let Status::Initial(first) = observer.status(at(0)) else {
        panic!("expected initial observation")
    };
    assert!(observer.accepted().is_none());
    assert!(!observer.observe(&before, at(1)).unwrap());
    assert_eq!(observer.status(at(1)), Status::Initial(first));
    assert!(observer.accept(first, at(1)));

    assert!(observer.observe(&after, at(2)).unwrap());
    let Status::Changes(next, changes) = observer.status(at(2)) else {
        panic!("expected changes")
    };
    assert_eq!(
        changes
            .iter()
            .map(|change| (change.name(), change.kind()))
            .collect::<Vec<_>>(),
        vec![
            ("refs/heads/gone", Change::Deleted),
            ("refs/heads/main", Change::Moved),
            ("refs/tags/v1", Change::Added),
        ]
    );
    assert!(!observer.observe(&after, at(3)).unwrap());
    assert_eq!(observer.status(at(3)), Status::Changes(next, changes));
    assert!(!observer.accept(first, at(3)));
    assert!(observer.accept(next, at(3)));
    assert_eq!(observer.status(at(3)), Status::Current);
}

#[test]
fn stale_and_failed_observations_preserve_the_baseline() {
    let before = advertisement(&[("refs/heads/main", 'a')]);
    let after = advertisement(&[("refs/heads/main", 'b')]);
    let mut observer = Observer::new(at(5));
    observer.observe(&before, at(0)).unwrap();
    let Status::Initial(first) = observer.status(at(0)) else {
        panic!("expected initial observation")
    };
    assert!(observer.accept(first, at(0)));
    let accepted = observer.accepted().unwrap().clone();
    observer.observe(&after, at(1)).unwrap();
    let Status::Changes(next, _) = observer.status(at(1)) else {
        panic!("expected changes")
    };
    assert_eq!(observer.status(at(6)), Status::Stale);
    assert!(!observer.accept(next, at(6)));
    assert_eq!(
        observer.observe(b"invalid", at(7)),
        Err(ParseError::Malformed)
    );
    assert_eq!(observer.status(at(7)), Status::Unavailable);
    assert!(!observer.accept(next, at(7)));
    assert_eq!(observer.accepted(), Some(&accepted));
    observer.observe(&after, at(8)).unwrap();
    let Status::Changes(recovered, _) = observer.status(at(8)) else {
        panic!("expected changes")
    };
    assert_ne!(recovered, next);
    observer.unavailable();
    assert_eq!(observer.status(at(8)), Status::Unavailable);
    assert_eq!(observer.accepted(), Some(&accepted));
}

#[test]
fn reports_each_missing_guard_line_and_treats_other_syntax_as_unverified() {
    let wanted = [
        PushGuard {
            url: "https://blocked.invalid/",
            instead_of: "https://git.example/",
        },
        PushGuard {
            url: "https://blocked.invalid/",
            instead_of: "https://other.example/",
        },
    ];
    let config =
        "[url \"https://blocked.invalid/\"]\n  PUSHInsteadOf = \"https://git.example/\" # local\n";
    assert_eq!(
        check_push_guard(config, &wanted),
        GuardReport::Missing(vec![wanted[1]])
    );
    let complete = format!("{config}  pushInsteadOf = https://other.example/\n");
    assert_eq!(check_push_guard(&complete, &wanted), GuardReport::Present);
    for extra in [
        "[include]\npath = other",
        "[includeIf \"gitdir:/place/\"]\npath = other",
        "[url.old]",
        "broken = \\\n    other",
    ] {
        assert_eq!(
            check_push_guard(&format!("{complete}{extra}"), &wanted),
            GuardReport::Unverified
        );
    }
}

#[test]
fn acceptance_is_scoped_to_the_observation_presented() {
    let mut first = Observer::new(at(5));
    let mut second = Observer::new(at(5));
    first
        .observe(&advertisement(&[("refs/heads/main", 'a')]), at(0))
        .unwrap();
    second
        .observe(&advertisement(&[("refs/heads/other", 'b')]), at(0))
        .unwrap();
    let Status::Initial(id) = first.status(at(0)) else {
        panic!("expected initial observation")
    };
    assert!(!second.accept(id, at(0)));
    assert!(second.accepted().is_none());
}
