use std::fmt;

use oxidepm_adapter_proto::messages::{ActorView, InvokeParams};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Denied(&'static str);

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Denied {}

/// Require the human actor class supplied by the daemon.
pub fn require_human(actor: &ActorView) -> Result<(), Denied> {
    if actor.class != "human" {
        return Err(Denied("only a human actor may run this command"));
    }
    Ok(())
}

/// Call before a verb performs a change that requires a live invocation.
pub fn require_live(call: &InvokeParams) -> Result<(), Denied> {
    if call.dry_run {
        return Err(Denied(
            "this command changes state and cannot run as a dry run",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor(class: &str) -> ActorView {
        ActorView {
            class: class.into(),
            label: "fixture".into(),
        }
    }

    #[test]
    fn require_human_refuses_every_other_class() {
        assert!(require_human(&actor("human")).is_ok());
        for class in ["ai", "adapter", "system", "Human", "unknown", ""] {
            assert!(require_human(&actor(class)).is_err(), "{class:?}");
        }
    }

    #[test]
    fn require_live_refuses_dry_run() {
        let mut call = InvokeParams {
            verb: "probe".into(),
            argv: vec![],
            cwd: "/".into(),
            dry_run: false,
            actor: actor("human"),
            tty: false,
        };
        assert!(require_live(&call).is_ok());
        call.dry_run = true;
        let denied = require_live(&call).unwrap_err();
        assert!(denied.to_string().contains("dry run"));
    }
}
