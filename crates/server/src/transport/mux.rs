//! Several transports in front of one server.

use super::{ServerTransport, CHANNEL_CAPACITY};
use async_trait::async_trait;
use futures::FutureExt;
use kudel_protocol::{CloseReason, SessionId, TransportCommand, TransportEvent};
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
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
/// A transport that hangs does not hold up the others either: its queue grows to a
/// limit, and then players whose messages no longer fit are disconnected.
/// On shutdown all transports share five seconds to send queued messages.
/// Any transport still running after that is cancelled.
///
/// Reliability is a property of a transport, not of the whole server: wrap UDP
/// with [`ReliableServerLink`](super::ReliableServerLink) before adding it. Every
/// client sets its own `reliability` to match the transport it uses.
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

/// Messages that may wait for one transport. A working transport takes them almost
/// at once, so this is about a second of traffic of a big server.
const MAX_QUEUED: usize = 65_536;

/// Allow the built-in transports to finish their own graceful shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Commands on their way to one transport. Adding one never waits.
struct Output {
    queue: mpsc::UnboundedSender<TransportCommand>,
    queued: Arc<AtomicUsize>,
}

impl Output {
    /// Returns `false` if the transport is too far behind to take another message.
    /// A `Close` always fits: there is at most one per session.
    fn push(&self, command: TransportCommand) -> bool {
        if matches!(command, TransportCommand::Send(_))
            && self.queued.load(Ordering::Relaxed) >= MAX_QUEUED
        {
            return false;
        }
        self.queued.fetch_add(1, Ordering::Relaxed);
        // Fails only if the transport is gone, and then so is the session.
        let _ = self.queue.send(command);
        true
    }
}

/// Hands queued commands to the transport. Never returns, but closes `commands`
/// once the queue is closed and empty.
async fn pump(
    mut queue: mpsc::UnboundedReceiver<TransportCommand>,
    queued: Arc<AtomicUsize>,
    commands: mpsc::Sender<TransportCommand>,
) {
    while let Some(command) = queue.recv().await {
        queued.fetch_sub(1, Ordering::Relaxed);
        if commands.send(command).await.is_err() {
            break;
        }
    }
    drop(commands);
    std::future::pending().await
}

fn panic_text(panic: &(dyn Any + Send)) -> String {
    let text = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    format!("the transport panicked: {}", text.unwrap_or("no message"))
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
            let (queue_tx, queue_rx) = mpsc::unbounded_channel();
            let queued = Arc::new(AtomicUsize::new(0));
            names.push(name);
            outputs.push(Output {
                queue: queue_tx,
                queued: queued.clone(),
            });
            let (events, routes) = (events.clone(), routes.clone());
            tasks.spawn(async move {
                let stopped = Notify::new();
                let running = async {
                    // A panic must not leave the players of this transport behind.
                    let running = async move { start(event_tx, command_rx).await };
                    let result = AssertUnwindSafe(running)
                        .catch_unwind()
                        .await
                        .unwrap_or_else(|panic| Err(panic_text(&*panic)));
                    stopped.notify_one();
                    result
                };
                let forward = forward(index, event_rx, &stopped, &events, &routes);
                let (result, ()) = tokio::select! {
                    done = async { tokio::join!(running, forward) } => done,
                    () = pump(queue_rx, queued, command_tx) => unreachable!("pump never returns"),
                };
                abandon(index, &result, &events, &routes).await;
                (index, result)
            });
        }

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
                        if !outputs[index].push(command) {
                            tracing::warn!(session = %session_id, transport = %names[index], "Transport is stuck, dropping a player");
                            lock(&routes).remove(&session_id);
                            outputs[index].push(TransportCommand::Close(session_id));
                            let closed = TransportEvent::Closed {
                                session_id,
                                reason: CloseReason::Overloaded,
                            };
                            if events.send(closed).await.is_err() {
                                break;
                            }
                        }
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
                        tracing::error!(%error, "Transport task failed");
                        last_error = Some(error.to_string());
                    }
                    None => return Err(MuxError::NoTransports(last_error.unwrap_or_default())),
                },
            }
        }

        drop(outputs);
        let drain = async { while tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(SHUTDOWN_GRACE, drain).await.is_err() {
            tracing::warn!(
                remaining = tasks.len(),
                "Cancelling transports after shutdown timeout"
            );
            tasks.shutdown().await;
        }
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
    stopped: &Notify,
    events: &mpsc::Sender<TransportEvent>,
    routes: &Routes,
) {
    loop {
        let event = tokio::select! {
            event = from_transport.recv() => event,
            // Tasks the transport left running must not keep the channel open.
            () = stopped.notified() => {
                from_transport.close();
                continue;
            }
        };
        let Some(event) = event else { return };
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    struct Stuck(oneshot::Sender<()>);

    #[async_trait]
    impl ServerTransport for Stuck {
        type Error = std::convert::Infallible;

        async fn run(
            self,
            _events: mpsc::Sender<TransportEvent>,
            mut commands: mpsc::Receiver<TransportCommand>,
        ) -> Result<(), Self::Error> {
            let _until_cancelled = self.0;
            assert!(commands.recv().await.is_none());
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_stuck_transports_after_one_shared_deadline() {
        let (a, done_a) = oneshot::channel();
        let (b, done_b) = oneshot::channel();
        let (events, commands, task) = Mux::new().with("a", Stuck(a)).with("b", Stuck(b)).start();
        let start = tokio::time::Instant::now();
        drop(events);
        drop(commands);
        tokio::time::timeout(SHUTDOWN_GRACE + Duration::from_secs(1), task)
            .await
            .expect("Mux did not stop")
            .unwrap()
            .unwrap();
        assert!(start.elapsed() >= SHUTDOWN_GRACE);
        assert!(done_a.await.is_err());
        assert!(done_b.await.is_err());
    }
}
