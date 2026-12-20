mod cast;
pub(crate) mod dlna;

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::platform::casting::{Capture, Error};
use crate::sender::{self, Admission, Decision, Status};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Protocol {
    Softscreen,
    GoogleCast,
    AirPlay,
    Dlna { location: String },
}

impl Protocol {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Softscreen => "Softscreen",
            Self::GoogleCast => "Google Cast",
            Self::AirPlay => "AirPlay (mirroring unavailable)",
            Self::Dlna { .. } => "DLNA (buffered, potentially unencrypted)",
        }
    }
}

/// The Android service receives a TV target without a Softscreen admission lease.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum Target {
    GoogleCast(SocketAddr),
    Dlna {
        address: SocketAddr,
        location: String,
    },
}

pub(crate) enum Destination {
    Softscreen(Admission),
    Tv(Target),
}

pub(crate) async fn cast(
    destination: Destination,
    capture: Capture,
    stop: oneshot::Receiver<()>,
    decisions: mpsc::UnboundedReceiver<Decision>,
    status: impl Fn(Status),
) -> Result<(), Error> {
    match destination {
        Destination::Softscreen(admission) => {
            sender::cast(admission, capture, stop, decisions, status).await
        }
        Destination::Tv(Target::GoogleCast(address)) => {
            cast::cast(address, capture, stop, status).await
        }
        Destination::Tv(Target::Dlna { address, location }) => {
            dlna::cast(&location, address, capture, stop, status).await
        }
    }
}
