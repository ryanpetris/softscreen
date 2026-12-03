use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use zbus::{Connection, block_on, connection::Builder};

const SERVICE: &str = "org.freedesktop.ScreenSaver";
const PATH: &str = "/org/freedesktop/ScreenSaver";

struct Inhibitor<'a> {
    connection: &'a Connection,
    cookie: u32,
}

impl<'a> Inhibitor<'a> {
    fn acquire(connection: &'a Connection) -> zbus::Result<Self> {
        let cookie = block_on(connection.call_method(
            Some(SERVICE),
            PATH,
            Some(SERVICE),
            "Inhibit",
            &("Softscreen", "Keep screen awake"),
        ))?
        .body()
        .deserialize()?;
        Ok(Self { connection, cookie })
    }
}

impl Drop for Inhibitor<'_> {
    fn drop(&mut self) {
        let _ = block_on(self.connection.call_method(
            Some(SERVICE),
            PATH,
            Some(SERVICE),
            "UnInhibit",
            &(self.cookie,),
        ));
    }
}

pub fn run(states: Receiver<bool>) {
    let connection = match block_on(
        Builder::session()
            .method_timeout(Duration::from_secs(2))
            .build(),
    ) {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!("Could not inhibit screen blanking: {error}");
            return;
        }
    };
    let mut wanted = false;
    let mut inhibitor = None;
    let mut reported = false;
    loop {
        // A failed request is retried, as the screensaver service can start
        // after Softscreen does when both start with the session.
        let next = if wanted && inhibitor.is_none() {
            states.recv_timeout(Duration::from_secs(5))
        } else {
            states.recv().map_err(RecvTimeoutError::from)
        };
        match next {
            Ok(state) => wanted = state,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if !wanted {
            inhibitor = None;
            reported = false;
        } else if inhibitor.is_none() {
            match Inhibitor::acquire(&connection) {
                Ok(held) => inhibitor = Some(held),
                Err(error) if !reported => {
                    eprintln!("Could not inhibit screen blanking: {error}");
                    reported = true;
                }
                Err(_) => {}
            }
        }
    }
}
