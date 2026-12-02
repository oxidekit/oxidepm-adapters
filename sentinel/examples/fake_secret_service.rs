#[path = "../tests/support/fake_bus.rs"]
mod fake_bus;

use std::io;
use std::path::PathBuf;

use tokio::net::UnixListener;
use tokio::sync::watch;

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [path, mode] = args.as_slice() else {
        return Err(usage());
    };
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(usage());
    }
    let state = match mode.to_str() {
        Some("--locked") => fake_bus::State {
            running: true,
            has_default_collection: true,
            locked: true,
        },
        Some("--unlocked") => fake_bus::State {
            running: true,
            has_default_collection: true,
            locked: false,
        },
        Some("--absent") => fake_bus::State {
            running: false,
            has_default_collection: false,
            locked: false,
        },
        _ => return Err(usage()),
    };
    let listener = UnixListener::bind(&path)?;
    let (_state, receive) = watch::channel(state);
    fake_bus::serve(listener, receive).await
}

fn usage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: fake_secret_service /absolute/socket/path --locked|--unlocked|--absent",
    )
}
