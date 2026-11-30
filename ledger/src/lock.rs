use std::io;

use oxidepm_adapter_proto::messages::ActorView;

use crate::Row;

pub(crate) fn is_human(actor: Option<&ActorView>) -> bool {
    actor.is_some_and(|actor| actor.class == "human")
}

pub(crate) fn check_locked(row: Option<&Row>, actor: Option<&ActorView>) -> io::Result<()> {
    if row.is_some_and(|row| row.locked) && !is_human(actor) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "only a human actor may change a locked row",
        ));
    }
    Ok(())
}
