use oxidepm_adapter_proto::messages::ActorView;
use oxidepm_adapter_runs_kit::actor::{is_ai, require_human};

#[test]
fn classifies_the_actor_by_class() {
    for (class, human, ai) in [
        ("human", true, false),
        ("ai", false, true),
        ("adapter", false, false),
        ("Human", false, false),
    ] {
        let actor = ActorView {
            class: class.into(),
            label: "human".into(),
        };
        assert_eq!(is_ai(&actor), ai);
        if human {
            assert_eq!(require_human(&actor), Ok(()));
        } else {
            assert_eq!(
                require_human(&actor),
                Err("only a person may do this".into())
            );
        }
    }
}
