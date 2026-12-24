use super::*;
use crate::test_util::{commands, Commands};
use bytes::Bytes;

fn server(config: ServerConfig) -> (Server, Commands) {
    let (_, rx) = mpsc::channel(64);
    let (tx, out) = commands(64);
    (
        Server::with_full_config(
            rx,
            tx,
            CodecType::from_id(1).unwrap(),
            CodecType::from_id(1).unwrap(),
            config,
            None,
            None,
            NoCompressor,
            NoEncryptor,
        ),
        out,
    )
}
fn config() -> ServerConfig {
    ServerConfig {
        guest_resume: Some(Default::default()),
        max_concurrent_sessions: 1,
        ..Default::default()
    }
}
fn packet<T: serde::Serialize>(
    session: SessionId,
    route: u16,
    value: T,
    protected: bool,
) -> SessionEnvelope {
    SessionEnvelope {
        session_id: session,
        protected,
        envelope: Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            route,
            1,
            EnvelopeFlags::RELIABLE,
            CodecType::from_id(1).unwrap().encode(&value).unwrap(),
        ),
    }
}
impl Server {
    /// Handles one message as `tick()` would, without waiting for a transport.
    async fn deliver(&mut self, message: SessionEnvelope) -> Result<(), ServerError> {
        self.handle_session_envelope(message)?;
        self.flush().await
    }
}
fn open(server: &mut Server, session_id: SessionId) {
    server.handle_transport_event(TransportEvent::Opened {
        session_id,
        identity: PeerIdentity::Anonymous,
        reliability: ReliabilitySupport::On,
    });
}
async fn hello(server: &mut Server, session: SessionId, protected: bool) {
    open(server, session);
    late_hello(server, session, protected).await;
}
async fn late_hello(server: &mut Server, session: SessionId, protected: bool) {
    server
        .deliver(packet(
            session,
            routes::HELLO,
            Hello {
                guest_resume: true,
                protocol_version: CURRENT_PROTOCOL_VERSION,
                min_protocol_version: MIN_PROTOCOL_VERSION,
                codec_id: 1,
                schema_hash: 0,
                reliability: true,
            },
            protected,
        ))
        .await
        .unwrap();
}
async fn response<T: serde::de::DeserializeOwned>(out: &mut Commands, route: u16) -> T {
    loop {
        let p = out.recv().await.unwrap();
        if p.envelope.route_id == route {
            return CodecType::from_id(1)
                .unwrap()
                .decode(&p.envelope.payload)
                .unwrap();
        }
    }
}
fn initial(op: u8) -> ResumeRequest {
    ResumeRequest {
        player_id: None,
        token: None,
        operation: [op; 16],
    }
}
fn snapshot(id: u64) -> ResumeSnapshot {
    ResumeSnapshot {
        snapshot_id: id,
        route_id: 100,
        schema_hash: 0,
        codec_id: 1,
        payload: b"{}".to_vec(),
    }
}

#[tokio::test]
async fn snapshot_gate_blocks_game_and_late_owner_cleanup() {
    let mut cfg = config();
    cfg.guest_resume.as_mut().unwrap().max_pending = Some(2);
    let (mut server, mut out) = server(cfg);
    let old = SessionId::new_v4();
    hello(&mut server, old, true).await;
    server
        .deliver(packet(old, routes::RESUME_REQUEST, initial(1), true))
        .await
        .unwrap();
    let accepted: ResumeAccepted = response(&mut out, routes::RESUME_ACCEPTED).await;
    while server.event_rx.try_recv().is_ok() {}
    server.deliver(packet(old, 100, 1, true)).await.unwrap();
    assert!(server.event_rx.try_recv().is_err());
    server
        .supply_resume_snapshot(accepted.player_id, old, snapshot(10))
        .await
        .unwrap();
    server
        .deliver(packet(
            old,
            routes::SNAPSHOT_APPLIED,
            SnapshotApplied { snapshot_id: 9 },
            true,
        ))
        .await
        .unwrap();
    assert!(!server.guests.ready(old));
    let new = SessionId::new_v4();
    hello(&mut server, new, true).await;
    server
        .deliver(packet(
            new,
            routes::RESUME_REQUEST,
            ResumeRequest {
                player_id: Some(accepted.player_id),
                token: Some(accepted.token),
                operation: [2; 16],
            },
            true,
        ))
        .await
        .unwrap();
    assert!(server
        .supply_resume_snapshot(accepted.player_id, old, snapshot(11))
        .await
        .is_err());
    server
        .deliver(packet(
            old,
            routes::DISCONNECT,
            Disconnect {
                reason: DisconnectReason::ClientRequested,
                message: String::new(),
            },
            true,
        ))
        .await
        .unwrap();
    assert_eq!(server.player_id(new), Some(accepted.player_id));
    server.deliver(packet(old, 100, 2, true)).await.unwrap();
    assert!(!server.sessions.contains_key(&old));
    late_hello(&mut server, old, true).await;
    assert!(!server.sessions.contains_key(&old));
    server
        .supply_resume_snapshot(accepted.player_id, new, snapshot(12))
        .await
        .unwrap();
    server
        .deliver(packet(
            new,
            routes::SNAPSHOT_APPLIED,
            SnapshotApplied { snapshot_id: 10 },
            true,
        ))
        .await
        .unwrap();
    assert!(!server.guests.ready(new));
    server
        .deliver(packet(
            new,
            routes::SNAPSHOT_APPLIED,
            SnapshotApplied { snapshot_id: 12 },
            true,
        ))
        .await
        .unwrap();
    assert!(server.guests.ready(new));
    while server.event_rx.try_recv().is_ok() {}
    server.deliver(packet(new, 100, 3, true)).await.unwrap();
    assert!(
        matches!(server.event_rx.try_recv(),Ok(GameEvent::GameMessage { session_id, .. }) if session_id == new)
    );
}

#[tokio::test]
async fn resume_without_reliability_is_rejected_before_taking_a_slot() {
    let (mut s, mut out) = server(config());
    let id = SessionId::new_v4();
    s.handle_transport_event(TransportEvent::Opened {
        session_id: id,
        identity: PeerIdentity::Anonymous,
        reliability: ReliabilitySupport::Off,
    });
    s.deliver(packet(
        id,
        routes::HELLO,
        Hello {
            guest_resume: true,
            protocol_version: CURRENT_PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            codec_id: 1,
            schema_hash: 0,
            reliability: false,
        },
        true,
    ))
    .await
    .unwrap();
    let reply = out.try_recv().unwrap().envelope;
    assert_eq!(reply.route_id, routes::RESUME_ERROR);
    assert_eq!(
        s.control_codec
            .decode::<ResumeError>(&reply.payload)
            .unwrap(),
        ResumeError::Unsupported
    );
    assert_eq!(
        out.try_recv().unwrap().envelope.route_id,
        routes::DISCONNECT
    );
    assert!(matches!(out.0.try_recv(), Ok(TransportCommand::Close(closed)) if closed == id));
    assert_eq!(s.client_count(), 0);
    assert!(s.event_rx.try_recv().is_err());
    let next = SessionId::new_v4();
    hello(&mut s, next, true).await;
    assert_eq!(s.get_active_sessions(), [next]);
}

#[tokio::test]
async fn plaintext_and_disabled_resume_fail_closed_and_pending_is_bounded() {
    let (mut s, mut out) = server(config());
    let id = SessionId::new_v4();
    hello(&mut s, id, false).await;
    // A handshake still in progress counts against the pending limit.
    let other = SessionId::new_v4();
    hello(&mut s, other, true).await;
    assert!(!s.sessions.contains_key(&other));
    assert_eq!(
        response::<HelloError>(&mut out, routes::HELLO_ERROR)
            .await
            .reason,
        ErrorReason::ServerFull
    );
    // Wire ENCRYPTED flags are no evidence of authenticated UDP.
    let mut request = packet(id, routes::RESUME_REQUEST, initial(1), false);
    request.envelope.flags |= EnvelopeFlags::ENCRYPTED;
    s.deliver(request).await.unwrap();
    assert_eq!(
        response::<ResumeError>(&mut out, routes::RESUME_ERROR).await,
        ResumeError::Unsupported
    );
    assert_eq!(s.client_count(), 0);
    assert_eq!(
        out.try_recv().unwrap().envelope.route_id,
        routes::DISCONNECT
    );
    assert!(matches!(out.0.try_recv(), Ok(TransportCommand::Close(closed)) if closed == id));
    let next = SessionId::new_v4();
    hello(&mut s, next, true).await;
    assert_eq!(s.get_active_sessions(), [next]);
    let (mut s, mut out) = server(ServerConfig::default());
    hello(&mut s, SessionId::new_v4(), true).await;
    assert_eq!(
        response::<ResumeError>(&mut out, routes::RESUME_ERROR).await,
        ResumeError::Unsupported
    );
}

#[tokio::test]
async fn malformed_resume_and_oversized_snapshot_do_not_create_or_ready_guest() {
    let (mut s, mut out) = server(config());
    let id = SessionId::new_v4();
    hello(&mut s, id, true).await;
    let mut bad = packet(id, routes::RESUME_REQUEST, initial(1), true);
    bad.envelope.payload = Bytes::from_static(b"{");
    s.deliver(bad).await.unwrap();
    assert_eq!(
        response::<ResumeError>(&mut out, routes::RESUME_ERROR).await,
        ResumeError::InvalidToken
    );
    assert_eq!(s.guests.len(), 0);
    assert_eq!(s.client_count(), 0);
    let id = SessionId::new_v4();
    hello(&mut s, id, true).await;
    s.deliver(packet(id, routes::RESUME_REQUEST, initial(1), true))
        .await
        .unwrap();
    let accepted: ResumeAccepted = response(&mut out, routes::RESUME_ACCEPTED).await;
    let mut huge = snapshot(1);
    huge.payload = vec![255; MAX_RESUME_SNAPSHOT_BYTES + 1];
    assert!(s
        .supply_resume_snapshot(accepted.player_id, id, huge)
        .await
        .is_err());
    assert!(!s.guests.ready(id));
    let mut bad_ack = packet(
        id,
        routes::SNAPSHOT_APPLIED,
        SnapshotApplied { snapshot_id: 1 },
        true,
    );
    bad_ack.envelope.payload = Bytes::from_static(b"{");
    s.deliver(bad_ack).await.unwrap();
    assert!(!s.guests.ready(id));
}

#[tokio::test]
async fn detached_guest_occupies_capacity_but_can_resume_at_full_capacity() {
    let mut cfg = config();
    cfg.guest_resume.as_mut().unwrap().max_pending = Some(2);
    let (mut s, mut out) = server(cfg);
    let id = SessionId::new_v4();
    hello(&mut s, id, true).await;
    s.deliver(packet(id, routes::RESUME_REQUEST, initial(1), true))
        .await
        .unwrap();
    let accepted: ResumeAccepted = response(&mut out, routes::RESUME_ACCEPTED).await;
    s.retire_session(id, false);
    let other = SessionId::new_v4();
    hello(&mut s, other, true).await;
    s.deliver(packet(other, routes::RESUME_REQUEST, initial(2), true))
        .await
        .unwrap();
    assert_eq!(
        response::<ResumeError>(&mut out, routes::RESUME_ERROR).await,
        ResumeError::Capacity
    );
    assert_eq!(s.client_count(), 0);
    let retry = SessionId::new_v4();
    hello(&mut s, retry, true).await;
    s.deliver(packet(
        retry,
        routes::RESUME_REQUEST,
        ResumeRequest {
            player_id: Some(accepted.player_id),
            token: Some(accepted.token),
            operation: [3; 16],
        },
        true,
    ))
    .await
    .unwrap();
    let restored: ResumeAccepted = response(&mut out, routes::RESUME_ACCEPTED).await;
    assert_eq!(restored.player_id, accepted.player_id);
}

#[tokio::test]
async fn protocol_one_is_rejected_instead_of_creating_a_player() {
    let (mut s, mut out) = server(config());
    let id = SessionId::new_v4();
    open(&mut s, id);
    s.deliver(packet(
        id,
        routes::HELLO,
        Hello {
            guest_resume: false,
            protocol_version: 0x0100,
            min_protocol_version: 0x0100,
            codec_id: 1,
            schema_hash: 0,
            reliability: true,
        },
        true,
    ))
    .await
    .unwrap();
    assert_eq!(
        response::<HelloError>(&mut out, routes::HELLO_ERROR)
            .await
            .reason,
        ErrorReason::VersionMismatch
    );
    assert!(s.event_rx.try_recv().is_err());
}
