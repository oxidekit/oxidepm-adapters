use std::io;
use std::time::Duration;

use oxidepm_adapter_sentinel::dbus::{self, Reply};
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

#[derive(Clone, Copy)]
pub struct State {
    pub running: bool,
    pub has_default_collection: bool,
    pub locked: bool,
}

pub async fn serve(listener: UnixListener, state: watch::Receiver<State>) -> io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let current = *state.borrow();
        // Bound each connection so an incomplete client cannot stall the fixture.
        let _ = tokio::time::timeout(Duration::from_secs(6), connection(stream, current)).await;
    }
}

async fn connection(mut stream: UnixStream, state: State) -> io::Result<()> {
    let auth = dbus::external_auth(rustix::process::geteuid().as_raw());
    if dbus::read_auth_line(&mut stream).await? != auth[..auth.len() - 2] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    stream
        .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
        .await?;
    if dbus::read_auth_line(&mut stream).await? != b"BEGIN" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let collection = if state.has_default_collection {
        "/org/freedesktop/secrets/collection/default"
    } else {
        "/"
    };
    let mut expected = vec![
        ("Hello", Reply::String(":1.42".into())),
        ("NameHasOwner", Reply::Bool(state.running)),
    ];
    if state.running {
        expected.push(("ReadAlias", Reply::ObjectPath(collection.into())));
        if state.has_default_collection {
            expected.push(("Get", Reply::VariantBool(state.locked)));
        }
    }
    for (index, (member, reply)) in expected.into_iter().enumerate() {
        let frame = dbus::read_frame(&mut stream).await?;
        let call = frame.call()?;
        if call.member != member || (member == "Get" && call.path != collection) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        stream
            .write_all(&dbus::encode_reply(index as u32 + 1, call.serial, reply)?)
            .await?;
    }
    Ok(())
}
