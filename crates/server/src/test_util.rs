//! Channel ends of a pretend transport that opens a connection before each HELLO.

use kudel_protocol::{
    messages::routes, PeerIdentity, ReliabilitySupport, SessionEnvelope, TransportCommand,
    TransportEvent,
};
use tokio::sync::mpsc::{self, error::TryRecvError};

pub struct Events(pub mpsc::Sender<TransportEvent>);

impl Events {
    pub async fn send(&self, message: SessionEnvelope) -> Result<(), ()> {
        if message.envelope.route_id == routes::HELLO {
            self.open(message.session_id, PeerIdentity::Anonymous).await;
        }
        let message = TransportEvent::Message(message);
        self.0.send(message).await.map_err(drop)
    }

    pub async fn open(&self, session_id: kudel_protocol::SessionId, identity: PeerIdentity) {
        let opened = TransportEvent::Opened {
            session_id,
            identity,
            reliability: ReliabilitySupport::ClientChoice,
        };
        self.0.send(opened).await.unwrap();
    }

    pub fn is_empty(&self) -> bool {
        self.0.capacity() == self.0.max_capacity()
    }
}

/// Yields only messages; use the inner channel to see `Close` commands.
pub struct Commands(pub mpsc::Receiver<TransportCommand>);

impl Commands {
    pub async fn recv(&mut self) -> Option<SessionEnvelope> {
        loop {
            if let TransportCommand::Send(message) = self.0.recv().await? {
                return Some(message);
            }
        }
    }

    pub fn try_recv(&mut self) -> Result<SessionEnvelope, TryRecvError> {
        loop {
            if let TransportCommand::Send(message) = self.0.try_recv()? {
                return Ok(message);
            }
        }
    }
}

pub fn events(capacity: usize) -> (Events, mpsc::Receiver<TransportEvent>) {
    let (tx, rx) = mpsc::channel(capacity);
    (Events(tx), rx)
}

pub fn commands(capacity: usize) -> (mpsc::Sender<TransportCommand>, Commands) {
    let (tx, rx) = mpsc::channel(capacity);
    (tx, Commands(rx))
}

/// The other end of [`Commands`]: what the server would tell a transport.
#[derive(Clone)]
pub struct CommandTx(pub mpsc::Sender<TransportCommand>);

impl CommandTx {
    pub async fn send(&self, message: SessionEnvelope) -> Result<(), ()> {
        let command = TransportCommand::Send(message);
        self.0.send(command).await.map_err(drop)
    }

    pub async fn close(&self, session_id: kudel_protocol::SessionId) {
        let command = TransportCommand::Close(session_id);
        self.0.send(command).await.unwrap();
    }
}

/// The other end of [`Events`]. Yields only messages.
pub struct EventRx(pub mpsc::Receiver<TransportEvent>);

impl EventRx {
    pub async fn recv(&mut self) -> Option<SessionEnvelope> {
        loop {
            if let TransportEvent::Message(message) = self.0.recv().await? {
                return Some(message);
            }
        }
    }
}
