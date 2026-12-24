//! Several transports in front of one server.

use super::{ServerTransport, CHANNEL_CAPACITY};
use async_trait::async_trait;
use kudel_protocol::{CloseReason, SessionId, TransportCommand, TransportEvent};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

type RunFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
type Start = Box<
    dyn FnOnce(mpsc::Sender<TransportEvent>, mpsc::Receiver<TransportCommand>) -> RunFuture + Send,
>;
type OnFailure = Box<dyn FnMut(&str, &str) + Send>;

/// Lets one server accept players over several transports at once.
///
/// If a transport fails, its players are disconnected and the others go on. Use
/// [`on_failure`](Self::on_failure) to tell the host about it.
///
/// Reliability is a property of a transport, not of the whole server: wrap UDP
/// with [`ReliableServerLink`](super::ReliableServerLink) before adding it.
///
/// ```
/// use kudel_protocol::ReliabilityConfig;
/// use kudel_server::transport::{udp::UdpServer, MemoryServer, Mux, ReliableServerLink};
///
/// # let key = [0; 32];
/// let (local, connector) = MemoryServer::new();
/// let udp = UdpServer::new("0.0.0.0:8080".parse().unwrap()).with_datagram_encryption(key);
/// let transport = Mux::new()
///     .with("local", local)
///     .with("lan", ReliableServerLink::new(ReliabilityConfig::default()).wrap(udp))
///     .on_failure(|name, error| eprintln!("{name} is not available: {error}"));
/// ```
#[derive(Default)]
pub struct Mux {
    transports: Vec<(String, Start)>,
    on_failure: Option<OnFailure>,
}

/// Which transport owns a session.
type Routes = Arc<Mutex<HashMap<SessionId, usize>>>;

impl Mux {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a transport. The name is only used to report failures.
    pub fn with<T: ServerTransport>(mut self, name: impl Into<String>, transport: T) -> Self {
        let start: Start = Box::new(move |events, commands| {
            Box::pin(async move {
                transport
                    .run(events, commands)
                    .await
                    .map_err(|e| e.to_string())
            })
        });
        self.transports.push((name.into(), start));
        self
    }

    /// Called with the transport's name and error when it stops working.
    pub fn on_failure(mut self, callback: impl FnMut(&str, &str) + Send + 'static) -> Self {
        self.on_failure = Some(Box::new(callback));
        self
    }
}

#[async_trait]
impl ServerTransport for Mux {
    type Error = MuxError;

    /// Fails only when no transport is left.
    async fn run(
        mut self,
        events: mpsc::Sender<TransportEvent>,
        mut commands: mpsc::Receiver<TransportCommand>,
    ) -> Result<(), MuxError> {
        let routes: Routes = Routes::default();
        let mut names = Vec::new();
        let mut outputs = Vec::new();
        let mut tasks: JoinSet<(usize, Result<(), String>)> = JoinSet::new();
        for (index, (name, start)) in self.transports.into_iter().enumerate() {
            let (event_tx, event_rx) = mpsc::channel(CHANNEL_CAPACITY);
            let (command_tx, command_rx) = mpsc::channel(CHANNEL_CAPACITY);
            names.push(name);
            outputs.push(command_tx);
            let running = start(event_tx, command_rx);
            let (events, routes) = (events.clone(), routes.clone());
            tasks.spawn(async move {
                let forward = forward(index, event_rx, &events, &routes);
                let (result, ()) = tokio::join!(running, forward);
                abandon(index, &result, &events, &routes).await;
                (index, result)
            });
        }
        drop(events);

        let mut last_error = None;
        loop {
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { break };
                    let session_id = command.session_id();
                    let route = {
                        let mut routes = lock(&routes);
                        match command {
                            TransportCommand::Close(_) => routes.remove(&session_id),
                            TransportCommand::Send(_) => routes.get(&session_id).copied(),
                        }
                    };
                    if let Some(index) = route {
                        // Fails only if the transport is gone, and then so is the session.
                        let _ = outputs[index].send(command).await;
                    }
                }
                finished = tasks.join_next() => match finished {
                    Some(Ok((index, Err(error)))) => {
                        tracing::error!(transport = %names[index], %error, "Transport failed");
                        if let Some(callback) = &mut self.on_failure {
                            callback(&names[index], &error);
                        }
                        last_error = Some(format!("{}: {error}", names[index]));
                    }
                    Some(Ok((index, Ok(())))) => {
                        tracing::info!(transport = %names[index], "Transport stopped");
                    }
                    Some(Err(error)) => {
                        tracing::error!(%error, "Transport panicked");
                        last_error = Some(error.to_string());
                    }
                    None => return Err(MuxError::NoTransports(last_error.unwrap_or_default())),
                },
            }
        }

        // Every transport sends what it has queued and stops on its own.
        drop(outputs);
        while tasks.join_next().await.is_some() {}
        Ok(())
    }
}

fn lock(routes: &Routes) -> std::sync::MutexGuard<'_, HashMap<SessionId, usize>> {
    routes.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Passes events of one transport on and remembers which sessions are its own.
async fn forward(
    index: usize,
    mut from_transport: mpsc::Receiver<TransportEvent>,
    events: &mpsc::Sender<TransportEvent>,
    routes: &Routes,
) {
    while let Some(event) = from_transport.recv().await {
        match &event {
            TransportEvent::Opened { session_id, .. } => {
                lock(routes).insert(*session_id, index);
            }
            TransportEvent::Closed { session_id, .. } => {
                lock(routes).remove(session_id);
            }
            TransportEvent::Message(_) => {}
        }
        // Without a server there is nobody to serve: dropping the receiver tells
        // the transport.
        if events.send(event).await.is_err() {
            return;
        }
    }
}

/// Reports the end of every session a stopped transport leaves behind.
async fn abandon(
    index: usize,
    result: &Result<(), String>,
    events: &mpsc::Sender<TransportEvent>,
    routes: &Routes,
) {
    let orphans: Vec<SessionId> = {
        let mut routes = lock(routes);
        let orphans = routes
            .iter()
            .filter(|(_, owner)| **owner == index)
            .map(|(id, _)| *id)
            .collect();
        routes.retain(|_, owner| *owner != index);
        orphans
    };
    let reason = match result {
        Ok(()) => CloseReason::Lost("the transport stopped".into()),
        Err(error) => CloseReason::Unavailable(error.clone()),
    };
    for session_id in orphans {
        let closed = TransportEvent::Closed {
            session_id,
            reason: reason.clone(),
        };
        if events.send(closed).await.is_err() {
            return;
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MuxError {
    /// Every transport has stopped. Holds the last error, if there was one.
    #[error("no transport is left: {0}")]
    NoTransports(String),
}
