//! Identify the actor supplied by the daemon for a verb invocation.

use oxidepm_adapter_proto::messages::ActorView;

pub fn require_human(actor: &ActorView) -> Result<(), String> {
    if actor.class == "human" {
        Ok(())
    } else {
        Err("only a person may do this".into())
    }
}

pub fn is_ai(actor: &ActorView) -> bool {
    actor.class == "ai"
}
