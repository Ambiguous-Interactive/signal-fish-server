#[cfg(signal_fish_repository_tests)]
include!("reconnect_partial_write_tests.rs");

use super::*;
use crate::database::DatabaseConfig;
use crate::protocol::{ClientMessage, ServerMessage};
use crate::server::ServerConfig;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::task::Context;
use tokio_tungstenite::{connect_async, tungstenite::Message as TungsteniteMessage};

#[cfg(all(test, signal_fish_repository_tests))]
#[derive(Clone, Copy, Debug)]
pub(super) enum SocketFailureKind {
    SupervisorPanic,
    SupervisorReconnected,
    SupervisorBeforeTasks,
    ReaderAbort,
    WriterAbort,
    StatsAbort,
}

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) struct SocketFailureInjection {
    pub(super) kind: SocketFailureKind,
    pub(super) player_id: std::sync::Mutex<Option<PlayerId>>,
    pub(super) reached: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) static SOCKET_FAILURE_INJECTIONS: std::sync::LazyLock<
    dashmap::DashMap<String, Arc<SocketFailureInjection>>,
> = std::sync::LazyLock::new(dashmap::DashMap::new);

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) static RECEIVE_OWNERSHIP_PAUSES: std::sync::LazyLock<
    dashmap::DashMap<PlayerId, Arc<ReceiveOwnershipPause>>,
> = std::sync::LazyLock::new(dashmap::DashMap::new);

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) struct ReceiveOwnershipPause {
    pub(super) reached: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    finished: tokio::sync::Notify,
}

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) struct ReceiveFrameCompletion(pub(super) Arc<ReceiveOwnershipPause>);

#[cfg(all(test, signal_fish_repository_tests))]
impl Drop for ReceiveFrameCompletion {
    fn drop(&mut self) {
        self.0.finished.notify_one();
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
fn arm_receive_ownership_pause(player_id: PlayerId) -> Arc<ReceiveOwnershipPause> {
    let pause = Arc::new(ReceiveOwnershipPause {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        finished: tokio::sync::Notify::new(),
    });
    RECEIVE_OWNERSHIP_PAUSES.insert(player_id, Arc::clone(&pause));
    pause
}

/// A connection's tasks that live as long as the connection (#2019).
#[cfg(all(test, signal_fish_repository_tests))]
#[derive(Clone, Copy, Debug)]
pub(super) enum LongLivedTask {
    Supervisor,
    Send,
    Receive,
}

/// The size of each long-lived task's future, recorded where it is spawned,
/// for each connection by its request id. One test process can run several
/// connections at once, and two of them can have the same peer address, so a
/// test reads only the sizes of its own connection's request id.
#[cfg(all(test, signal_fish_repository_tests))]
pub(super) static LONG_LIVED_TASK_FUTURE_BYTES: std::sync::LazyLock<
    dashmap::DashMap<String, [usize; 3]>,
> = std::sync::LazyLock::new(dashmap::DashMap::new);

/// Takes the request id by value: a borrowed copy in the supervisor would
/// stay in its future's state, and the test would measure a larger future.
#[cfg(all(test, signal_fish_repository_tests))]
pub(super) fn record_long_lived_task_future<F>(
    request_id: String,
    task: LongLivedTask,
    future: &F,
) {
    let mut sizes = LONG_LIVED_TASK_FUTURE_BYTES.entry(request_id).or_default();
    let size = &mut sizes[task as usize];
    *size = (*size).max(std::mem::size_of_val(future));
}

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) static WRITER_SELECTION_PAUSES: std::sync::LazyLock<
    dashmap::DashMap<PlayerId, Arc<WriterSelectionPause>>,
> = std::sync::LazyLock::new(dashmap::DashMap::new);

#[cfg(all(test, signal_fish_repository_tests))]
pub(super) struct WriterSelectionPause {
    pub(super) reached: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    pub(super) queue: std::sync::Mutex<Option<outbound_queue::OutboundSender>>,
}

#[cfg(all(test, signal_fish_repository_tests))]
struct WriterSelectionPauseRegistration {
    player_id: PlayerId,
    pause: Arc<WriterSelectionPause>,
}

#[cfg(all(test, signal_fish_repository_tests))]
impl Drop for WriterSelectionPauseRegistration {
    fn drop(&mut self) {
        WRITER_SELECTION_PAUSES.remove(&self.player_id);
        self.pause.release.notify_one();
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
fn arm_writer_selection_pause(player_id: PlayerId) -> WriterSelectionPauseRegistration {
    let pause = Arc::new(WriterSelectionPause {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        queue: std::sync::Mutex::new(None),
    });
    WRITER_SELECTION_PAUSES.insert(player_id, Arc::clone(&pause));
    WriterSelectionPauseRegistration { player_id, pause }
}

#[tokio::test(start_paused = true)]
async fn peer_close_reader_bounds_silence_and_does_not_restart_on_data() {
    let budget = CLOSE_WRITE_TIMEOUT.saturating_mul(REGISTERED_SHUTDOWN_CLOSE_WRITE_STEPS);
    let started = Instant::now();
    let mut silent = futures_util::stream::pending::<Result<Message, ()>>();
    drain_peer_close(&mut silent, started + budget).await;
    assert_eq!(started.elapsed(), budget);

    let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let producer_count = Arc::clone(&produced);
    let mut data = futures_util::stream::unfold((), move |()| {
        let count = Arc::clone(&producer_count);
        async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            count.fetch_add(1, Ordering::Relaxed);
            Some((
                Ok::<_, ()>(Message::Text("late application frame".into())),
                (),
            ))
        }
    })
    .boxed();
    let started = Instant::now();
    drain_peer_close(&mut data, started + budget).await;
    assert_eq!(started.elapsed(), budget);
    assert_eq!(produced.load(Ordering::Relaxed), 7);

    let polled = AtomicBool::new(false);
    let mut ready = futures_util::stream::poll_fn(|_| {
        polled.store(true, Ordering::Relaxed);
        std::task::Poll::Ready(Some(Ok::<_, ()>(Message::Text("late".into()))))
    });
    drain_peer_close(&mut ready, Instant::now()).await;
    assert!(!polled.load(Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn peer_close_reader_yields_while_peer_data_stays_ready() {
    let reached = Arc::new(tokio::sync::Notify::new());
    let observed = Arc::clone(&reached);
    let deadline = Instant::now() + Duration::from_secs(4);
    let task = tokio::spawn(async move {
        let mut ready = futures_util::stream::poll_fn(|_| {
            observed.notify_one();
            std::task::Poll::Ready(Some(Ok::<_, ()>(Message::Text("late".into()))))
        });
        drain_peer_close(&mut ready, deadline).await;
    });
    reached.notified().await;
    tokio::time::advance(Duration::from_secs(4)).await;
    task.await
        .expect("ready peer data cannot starve the close deadline");
}

#[tokio::test(start_paused = true)]
async fn peer_close_reader_stops_on_close_error_or_eof() {
    for terminal in [Some(Ok(Message::Close(None))), Some(Err(())), None] {
        let has_terminal = terminal.is_some();
        let mut frames = futures_util::stream::iter(
            std::iter::once(Ok(Message::Text("in flight".into())))
                .chain(terminal)
                .chain(has_terminal.then_some(Ok(Message::Text("unread tail".into())))),
        );
        let started = Instant::now();
        drain_peer_close(&mut frames, started + Duration::from_secs(4)).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(frames.next().await.is_some(), has_terminal);
    }
}

async fn test_server() -> Arc<EnhancedGameServer> {
    test_server_with_config(ServerConfig::default()).await
}

async fn test_server_with_config(config: ServerConfig) -> Arc<EnhancedGameServer> {
    EnhancedGameServer::new(
        config,
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("construct connection test server")
}

#[tokio::test(start_paused = true)]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn old_socket_receive_frame_cannot_affect_restored_player() {
    use crate::protocol::ServerMessage;

    // Real socket readiness must use the real clock before any I/O starts.
    // A paused clock can expire the timeout before the OS finishes the handshake.
    tokio::time::resume();

    let repeated_auth = ClientMessage::Authenticate {
        app_id: "public".to_string(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        game_data_codecs: None,
    };
    for stale_frame in [
        TungsteniteMessage::Text("{".into()),
        TungsteniteMessage::Ping(Vec::new().into()),
        TungsteniteMessage::Pong(Vec::new().into()),
        TungsteniteMessage::Binary(vec![1, 2, 3].into()),
        TungsteniteMessage::Text(serde_json::to_string(&repeated_auth).unwrap().into()),
    ] {
        let server = test_server_with_config(ServerConfig {
            heartbeat_throttle: Duration::ZERO,
            rate_limit_config: crate::rate_limit::RateLimitConfig {
                max_inbound_error_replies: 1,
                ..crate::rate_limit::RateLimitConfig::default()
            },
            ..ServerConfig::default()
        })
        .await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind socket test listener");
        let addr = listener.local_addr().expect("read socket test address");
        let app = super::super::routes::create_standalone_router("http://localhost:3000")
            .with_state(Arc::clone(&server));
        let serve_task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve socket test");
        });
        let (mut old_socket, _) = tokio::time::timeout(
            Duration::from_secs(10),
            connect_async(format!("ws://{addr}/v3/ws")),
        )
        .await
        .expect("old socket connect timeout")
        .expect("connect old socket");
        let join = ClientMessage::JoinRoom {
            game_name: "stale-receive".to_string(),
            room_code: None,
            player_name: "old".to_string(),
            max_players: Some(2),
            supports_authority: Some(true),
            relay_transport: None,
            password: None,
            join_only: None,
        };
        old_socket
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&join).unwrap().into(),
            ))
            .await
            .expect("join from old socket");
        let join_deadline = Instant::now() + Duration::from_secs(10);
        let (old_id, room_id, token) = loop {
            let frame = tokio::time::timeout_at(join_deadline, old_socket.next())
                .await
                .expect("join response timeout")
                .expect("join response frame")
                .expect("read join response");
            if let TungsteniteMessage::Text(text) = frame {
                if let ServerMessage::RoomJoined(payload) =
                    serde_json::from_str::<ServerMessage>(&text).expect("decode join response")
                {
                    break (
                        payload.player_id,
                        payload.room_id,
                        payload.reconnection_token.expect("v3 reconnect token"),
                    );
                }
            }
        };

        let pause = arm_receive_ownership_pause(old_id);
        old_socket
            .send(stale_frame.clone())
            .await
            .expect("send stale frame");
        tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
            .await
            .expect("old frame did not reach receive pause");
        server.unregister_client(&old_id).await;

        let (replacement_tx, mut replacement_rx) = tokio::sync::mpsc::channel(16);
        let transient_id = server
            .register_client(replacement_tx, "127.0.0.1:48180".parse().unwrap())
            .await
            .expect("register replacement");
        server.set_client_protocol(
            &transient_id,
            NegotiatedProtocol {
                version: 3,
                transports: vec![Transport::Relay],
                topologies: vec![Topology::Relay],
            },
        );
        assert!(
            server
                .handle_reconnect(&transient_id, &old_id, &room_id, &token)
                .await
        );
        let baseline = tokio::time::timeout(Duration::from_secs(10), replacement_rx.recv())
            .await
            .expect("reconnect baseline timeout")
            .expect("replacement channel stays open");
        assert!(matches!(baseline.as_ref(), ServerMessage::Reconnected(_)));
        let authority = replacement_rx.try_recv().expect("restored authority event");
        assert!(matches!(
            authority.as_ref(),
            ServerMessage::AuthorityChanged {
                authority_player: Some(player_id),
                you_are_authority: true,
            } if *player_id == old_id
        ));
        match replacement_rx.try_recv() {
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
            other => panic!("unexpected message after reconnect baseline: {other:?}"),
        }

        let heartbeat_updates_before = server.metrics().heartbeat_updates.load(Ordering::Relaxed);
        pause.release.notify_one();
        tokio::time::timeout(Duration::from_secs(10), pause.finished.notified())
            .await
            .expect("old frame did not finish");
        match replacement_rx.try_recv() {
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
            other => panic!("old frame affected replacement: {stale_frame:?}, {other:?}"),
        }
        assert_eq!(
            server.metrics().heartbeat_updates.load(Ordering::Relaxed),
            heartbeat_updates_before,
            "old control frame refreshed replacement activity: {stale_frame:?}"
        );

        server
            .send_error_to_player_from_lifecycle(
                &old_id,
                "current refusal".to_string(),
                Some(ErrorCode::InvalidInput),
                server
                    .client_lifecycle(&old_id)
                    .expect("replacement lifecycle"),
            )
            .await
            .expect("current socket refusal");
        let current_reply = tokio::time::timeout(Duration::from_secs(10), replacement_rx.recv())
            .await
            .expect("current refusal timeout")
            .expect("replacement channel stays open");
        assert!(
            matches!(current_reply.as_ref(), ServerMessage::Error { message, error_code: Some(ErrorCode::InvalidInput) } if message == "current refusal"),
            "old frame charged the replacement's only reply: {stale_frame:?}, {current_reply:?}"
        );

        drop(old_socket);
        server.unregister_client(&old_id).await;
        assert_eq!(
            server
                .wait_for_shutdown_connections(
                    crate::websocket::registered_connection_shutdown_settle_timeout(),
                )
                .await,
            0,
            "old socket handler must finish before releasing the server"
        );
        serve_task.abort();
        let _ = serve_task.await;
    }
}

/// A05/A06: cut two real TCP sockets after the server serialized the
/// baseline, before the relay delivers it to the client. This controls
/// post-write loss, not partial writes, TLS, or a pre-commit disconnect.
#[tokio::test]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn test_lost_reconnected_wire_response_requires_fresh_join() {
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio_tungstenite::{accept_async, WebSocketStream};

    async fn receive<S: AsyncRead + AsyncWrite + Unpin>(
        socket: &mut WebSocketStream<S>,
    ) -> ServerMessage {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let frame = tokio::time::timeout_at(deadline, socket.next())
                .await
                .expect("server response timeout")
                .expect("server response stream ended")
                .expect("server response socket error");
            if let TungsteniteMessage::Text(text) = frame {
                return serde_json::from_str(&text).expect("decode server response");
            }
        }
    }

    async fn send<S: AsyncRead + AsyncWrite + Unpin>(
        socket: &mut WebSocketStream<S>,
        message: &ClientMessage,
    ) {
        tokio::time::timeout(
            Duration::from_secs(10),
            socket.send(TungsteniteMessage::Text(
                serde_json::to_string(message).unwrap().into(),
            )),
        )
        .await
        .expect("client send timeout")
        .expect("client send error");
    }

    for lose_response in [false, true] {
        let server = test_server().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind reconnect server");
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/v3/ws");
        let app = super::super::routes::create_standalone_router("http://localhost:3000")
            .with_state(Arc::clone(&server));
        let serve_task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve reconnect server");
        });
        let mut proxy_task = None;
        let exchange = async {
            let join = |room_code, player_name: &str| ClientMessage::JoinRoom {
                game_name: "lost-reconnect-wire".to_string(),
                room_code,
                player_name: player_name.to_string(),
                max_players: Some(2),
                supports_authority: Some(true),
                relay_transport: None,
                password: None,
                join_only: None,
            };
            let (mut incumbent, _) = connect_async(&url).await.unwrap();
            send(&mut incumbent, &join(None, "incumbent")).await;
            let ServerMessage::RoomJoined(room) = receive(&mut incumbent).await else {
                panic!("incumbent must create room");
            };
            let (mut original, _) = connect_async(&url).await.unwrap();
            send(
                &mut original,
                &join(Some(room.room_code.clone()), "recovering"),
            )
            .await;
            let ServerMessage::RoomJoined(original_join) = receive(&mut original).await else {
                panic!("original socket must join room");
            };
            let player_id = original_join.player_id;
            let old_token = original_join.reconnection_token.expect("original v3 token");
            // A physical drop must create the pending record; do not call unregister.
            drop(original);
            let manager = server.reconnection_manager().expect("reconnect manager");
            tokio::time::timeout(Duration::from_secs(10), async {
                while !manager.has_pending_reconnection(&player_id).await {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("original TCP loss did not arm reconnect");

            let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind response-loss relay");
            let proxy_addr = proxy_listener.local_addr().unwrap();
            let upstream_url = url.clone();
            proxy_task = Some(tokio::spawn(async move {
                let (tcp, _) = proxy_listener.accept().await.unwrap();
                let mut downstream = accept_async(tcp).await.unwrap();
                let (mut upstream, _) = connect_async(upstream_url).await.unwrap();
                loop {
                    tokio::select! {
                        frame = downstream.next() => {
                            upstream.send(frame.expect("client relay frame").unwrap())
                                .await.expect("forward client frame");
                        }
                        frame = upstream.next() => {
                            let frame = frame.expect("server relay frame").unwrap();
                            let baseline = match &frame {
                                TungsteniteMessage::Text(text) => {
                                    match serde_json::from_str::<ServerMessage>(text).unwrap() {
                                        ServerMessage::Reconnected(payload) => Some(payload),
                                        _ => None,
                                    }
                                }
                                _ => None,
                            };
                            if let Some(payload) = baseline {
                                if !lose_response {
                                    downstream.send(frame).await.expect("forward baseline control");
                                }
                                // Drop both real transports without a WebSocket Close.
                                // The client never receives the lost baseline bytes.
                                drop(upstream);
                                drop(downstream);
                                return payload;
                            }
                            downstream.send(frame).await.expect("forward server frame");
                        }
                    }
                }
            }));
            let (mut reconnecting, _) = connect_async(format!("ws://{proxy_addr}")).await.unwrap();
            let reconnect = |auth_token| ClientMessage::Reconnect {
                player_id,
                room_id: room.room_id,
                auth_token,
            };
            send(&mut reconnecting, &reconnect(old_token.clone())).await;
            let intercepted_result = tokio::time::timeout(
                Duration::from_secs(10),
                proxy_task.as_mut().expect("relay task"),
            )
            .await;
            // A completed handle cannot be polled twice during cleanup.
            let intercepted = match intercepted_result {
                Ok(joined) => {
                    drop(proxy_task.take());
                    joined.expect("relay panicked")
                }
                Err(_) => panic!("relay never intercepted baseline"),
            };
            assert_eq!(intercepted.player_id, player_id);
            assert_eq!(intercepted.room_id, room.room_id);
            let rotated_token = intercepted.reconnection_token.expect("rotated wire token");
            assert!(
                rotated_token != old_token,
                "wire baseline must rotate the credential"
            );
            if lose_response {
                let end = tokio::time::timeout(Duration::from_secs(10), reconnecting.next())
                    .await
                    .expect("cut client transport remained open");
                assert!(
                    matches!(end, None | Some(Err(_))),
                    "lost-response client must observe transport loss without an application frame"
                );
            } else {
                let ServerMessage::Reconnected(observed) = receive(&mut reconnecting).await else {
                    panic!("forwarding control must deliver baseline");
                };
                assert!(observed.reconnection_token.as_ref() == Some(&rotated_token));
            }
            drop(reconnecting);
            tokio::time::timeout(Duration::from_secs(10), async {
                while !manager.has_pending_reconnection(&player_id).await {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("relay TCP loss did not arm reconnect");
            assert!(
                manager
                    .validate_reconnection(&player_id, &room.room_id, &rotated_token)
                    .await
                    .is_ok(),
                "physical loss must retain the rotated credential"
            );

            let (mut retry, _) = connect_async(&url).await.unwrap();
            send(&mut retry, &reconnect(old_token.clone())).await;
            assert!(
                matches!(
                    receive(&mut retry).await,
                    ServerMessage::ReconnectionFailed {
                        error_code: ErrorCode::ReconnectionTokenInvalid,
                        ..
                    }
                ),
                "spent credential must fail after wire loss"
            );
            if lose_response {
                // Use only the credential state the application actually received.
                send(
                    &mut retry,
                    &join(Some(room.room_code.clone()), "recovering"),
                )
                .await;
                let ServerMessage::RoomJoined(fresh) = receive(&mut retry).await else {
                    panic!("fresh join must recover after lost response");
                };
                assert_eq!(fresh.room_id, room.room_id);
                assert_ne!(fresh.player_id, player_id);
                assert!(fresh.reconnection_token.is_some());
                let members = server
                    .database()
                    .get_room_players(&room.room_id)
                    .await
                    .expect("read recovered room membership");
                assert!(
                    members
                        .iter()
                        .any(|member| member.id == fresh.player_id && member.name == "recovering"),
                    "fresh identity must retain the requested player name"
                );
                assert!(
                    !members.iter().any(|member| member.id == player_id),
                    "lost identity must remain absent from live membership"
                );
                assert!(
                    manager.has_pending_reconnection(&player_id).await,
                    "fresh join must not consume the unknown credential's pending record"
                );
            } else {
                send(&mut retry, &reconnect(rotated_token)).await;
                assert!(
                    matches!(receive(&mut retry).await,
                        ServerMessage::Reconnected(payload) if payload.player_id == player_id),
                    "delivered credential must restore the original identity"
                );
            }
            drop(retry);
            drop(incumbent);
        };
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            std::panic::AssertUnwindSafe(exchange).catch_unwind(),
        )
        .await;
        if let Some(proxy) = proxy_task.take() {
            proxy.abort();
            let _ = proxy.await;
        }
        server.begin_shutdown_drain();
        server.close_connections_for_shutdown();
        let remaining = server
            .wait_for_shutdown_connections(
                crate::websocket::registered_connection_shutdown_settle_timeout(),
            )
            .await;
        serve_task.abort();
        let _ = serve_task.await;
        assert_eq!(remaining, 0, "reconnect experiment leaked socket handlers");
        match result {
            Ok(Ok(())) => {}
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => panic!("reconnect wire experiment exceeded its deadline"),
        }
    }
}

async fn closed_with_timeout(
    listener: &mut ConnectionCloseListener,
    context: &str,
) -> Option<CloseReason> {
    tokio::time::timeout(Duration::from_secs(1), listener.closed())
        .await
        .unwrap_or_else(|_| panic!("{context}: close listener never resolved"))
}

#[tokio::test(start_paused = true)]
async fn inbound_deadlines_reject_frames_ready_at_or_after_boundary() {
    for (kind, advance_by, context) in [
        (
            InboundDeadlineKind::Authentication,
            Duration::from_millis(10),
            "authentication input at deadline",
        ),
        (
            InboundDeadlineKind::Authentication,
            Duration::from_millis(11),
            "authentication input after deadline",
        ),
        (
            InboundDeadlineKind::Idle,
            Duration::from_millis(10),
            "idle input at deadline",
        ),
        (
            InboundDeadlineKind::Idle,
            Duration::from_millis(11),
            "idle input after deadline",
        ),
    ] {
        let (_signal, mut close) = ConnectionCloseSignal::channel();
        let (release, read) = tokio::sync::oneshot::channel();
        let deadline = Instant::now() + Duration::from_millis(10);
        let policy = InboundDeadline::for_connection(
            kind == InboundDeadlineKind::Idle,
            deadline,
            10,
            Some(Duration::from_millis(10)),
            10,
        );
        assert_eq!(policy.kind, kind, "{context}: selected policy");
        let mut timer = InboundDeadlineTimer::new();
        let mut bounded = Box::pin(policy.read(&mut close, &mut timer, read));

        assert!(
            futures_util::poll!(&mut bounded).is_pending(),
            "{context}: read must first be observed pending"
        );
        tokio::time::advance(advance_by).await;
        release.send(()).expect("release inbound frame");

        assert!(
            matches!(bounded.await, InboundRead::DeadlineElapsed),
            "{context}: expired input must not be admitted for {kind:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn inbound_deadlines_accept_frames_strictly_before_boundary() {
    for kind in [
        InboundDeadlineKind::Authentication,
        InboundDeadlineKind::Idle,
    ] {
        let (_signal, mut close) = ConnectionCloseSignal::channel();
        let (release, read) = tokio::sync::oneshot::channel();
        let deadline = Instant::now() + Duration::from_millis(10);
        let policy = InboundDeadline::for_connection(
            kind == InboundDeadlineKind::Idle,
            deadline,
            10,
            Some(Duration::from_millis(10)),
            10,
        );
        assert_eq!(policy.kind, kind);
        let mut timer = InboundDeadlineTimer::new();
        let mut bounded = Box::pin(policy.read(&mut close, &mut timer, read));

        assert!(
            futures_util::poll!(&mut bounded).is_pending(),
            "{kind:?}: read must first be observed pending"
        );
        tokio::time::advance(Duration::from_millis(9)).await;
        release.send(()).expect("release inbound frame");

        assert!(
            matches!(bounded.await, InboundRead::Completed(Ok(()))),
            "{kind:?}: input strictly before the deadline must remain healthy"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn inbound_reads_with_a_later_deadline_arm_the_timer_once() {
    // Issue #2018: every frame moves the idle deadline later. The timer is
    // armed for the first deadline only; later frames re-arm nothing.
    let (_close_signal, mut close) = ConnectionCloseSignal::channel();
    let mut timer = InboundDeadlineTimer::new();
    for frame in 0..100_u32 {
        let deadline = Instant::now() + Duration::from_secs(30);
        assert_eq!(
            read_before_deadline(&mut close, &mut timer, Some(deadline), async { frame }).await,
            InboundRead::Completed(frame),
        );
        tokio::time::advance(Duration::from_millis(5)).await;
    }
    assert_eq!(
        timer.arms, 1,
        "100 frames must not re-arm the inbound timer"
    );
}

#[tokio::test(start_paused = true)]
async fn inbound_deadline_expires_on_time_after_frames_moved_it() {
    let (_close_signal, mut close) = ConnectionCloseSignal::channel();
    let mut timer = InboundDeadlineTimer::new();
    // 100 frames, 5 ms apart (500 ms), with a 100 ms window.
    for frame in 0..100_u32 {
        let deadline = Instant::now() + Duration::from_millis(100);
        assert_eq!(
            read_before_deadline(&mut close, &mut timer, Some(deadline), async { frame }).await,
            InboundRead::Completed(frame),
        );
        tokio::time::advance(Duration::from_millis(5)).await;
    }
    let arms_after_frames = timer.arms;
    assert!(
        arms_after_frames <= 6,
        "the timer re-arms about once per window, not per frame: {arms_after_frames} arms"
    );
    // The timer is still armed for the first frame's deadline, which is
    // past. The current deadline is 100 ms after the last read starts.
    let started = Instant::now();
    let deadline = started + Duration::from_millis(100);
    let (_release, read) = tokio::sync::oneshot::channel::<()>();
    let outcome = read_before_deadline(&mut close, &mut timer, Some(deadline), read).await;
    assert_eq!(outcome, InboundRead::DeadlineElapsed);
    assert_eq!(
        Instant::now(),
        deadline,
        "the deadline must elapse exactly at the current deadline, not at a stale one"
    );
    assert!(
        timer.arms <= arms_after_frames + 1,
        "at most one re-arm when a stale timer fires early: {} arms",
        timer.arms
    );
}

#[tokio::test(start_paused = true)]
async fn an_earlier_inbound_deadline_re_arms_the_timer_at_once() {
    let (_close_signal, mut close) = ConnectionCloseSignal::channel();
    let mut timer = InboundDeadlineTimer::new();
    let late = Instant::now() + Duration::from_secs(60);
    assert_eq!(
        read_before_deadline(&mut close, &mut timer, Some(late), async { 1 }).await,
        InboundRead::Completed(1),
    );
    let early = Instant::now() + Duration::from_millis(10);
    let (_release, read) = tokio::sync::oneshot::channel::<()>();
    assert_eq!(
        read_before_deadline(&mut close, &mut timer, Some(early), read).await,
        InboundRead::DeadlineElapsed,
    );
    assert_eq!(
        Instant::now(),
        early,
        "an earlier deadline must not wait for the later timer"
    );
    assert_eq!(timer.arms, 2);
}

#[tokio::test(start_paused = true)]
async fn inbound_close_request_precedes_ready_deadline_and_frame() {
    let (signal, mut close) = ConnectionCloseSignal::channel();
    let (release, read) = tokio::sync::oneshot::channel();
    let deadline = Instant::now() + Duration::from_millis(10);
    let policy = InboundDeadline::for_connection(false, deadline, 10, None, 0);
    let mut timer = InboundDeadlineTimer::new();
    let mut bounded = Box::pin(policy.read(&mut close, &mut timer, read));

    assert!(
        futures_util::poll!(&mut bounded).is_pending(),
        "read must first be observed pending"
    );
    tokio::time::advance(Duration::from_millis(10)).await;
    assert!(signal.request_close(CloseReason::Shutdown));
    release.send(()).expect("release inbound frame");

    assert!(matches!(
        bounded.await,
        InboundRead::CloseRequested(Some(CloseReason::Shutdown))
    ));
}

/// #2019: the writer's deadline and close helpers must lend their
/// operation, not own it. An `async fn` keeps its parameters in its future
/// beside its locals, so a helper that takes a future by value and pins it
/// stores that future twice, and each nesting level doubles it again. Before
/// this guard, that made each connection's send task about 37.8 KB.
#[tokio::test]
async fn writer_helpers_hold_their_operation_by_reference() {
    const OPERATION_BYTES: usize = 8192;
    const HELPER_CEILING: usize = 1024;
    let server = test_server().await;
    let player_id = PlayerId::from_u128(1);
    let (signal, mut close) = ConnectionCloseSignal::channel();
    let mut operation = std::pin::pin!(async {
        let held = [0_u8; OPERATION_BYTES];
        std::future::pending::<()>().await;
        std::hint::black_box(held);
    });
    assert!(
        std::mem::size_of_val(&*operation) >= OPERATION_BYTES,
        "the operation must hold its buffer across the await"
    );
    // A large expiry too, so a guard that stores its expiry future by
    // value fails the ceiling.
    let mut expiry = std::pin::pin!(async {
        let held = [0_u8; OPERATION_BYTES];
        std::future::pending::<()>().await;
        std::hint::black_box(held);
    });
    assert!(
        std::mem::size_of_val(&*expiry) >= OPERATION_BYTES,
        "the expiry must hold its buffer across the await"
    );

    // One statement per helper: each future and its borrow end there.
    let run_until_close_size =
        std::mem::size_of_val(&run_until_close(&mut close, operation.as_mut()));
    let guard_size = std::mem::size_of_val(&guard_reliable_sojourn(
        expiry.as_mut(),
        operation.as_mut(),
        &player_id,
        &server,
        &signal,
        Duration::from_secs(1),
    ));
    let selected_write_size = std::mem::size_of_val(&complete_selected_write(
        None,
        operation.as_mut(),
        &player_id,
        &server,
        &signal,
        Duration::from_secs(1),
    ));
    let deadline_size = std::mem::size_of_val(&super::super::complete_before_optional_deadline(
        None,
        operation.as_mut(),
    ));
    let close_write_size = std::mem::size_of_val(&registered_close_write_timeout(
        RegisteredConnectionCloseStep::SinkClose,
        operation.as_mut(),
    ));
    let sizes = [
        ("run_until_close", run_until_close_size),
        ("guard_reliable_sojourn", guard_size),
        ("complete_selected_write", selected_write_size),
        ("complete_before_optional_deadline", deadline_size),
        ("registered_close_write_timeout", close_write_size),
    ];
    for (helper, size) in sizes {
        assert!(
            size <= HELPER_CEILING,
            "{helper} future is {size} bytes with an {OPERATION_BYTES}-byte operation: \
                 it must hold the operation by pinned reference"
        );
    }
}

#[tokio::test]
async fn send_loop_close_request_precedes_ready_socket_work() {
    let (signal, mut close) = ConnectionCloseSignal::channel();
    let (release, gate) = tokio::sync::oneshot::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let completed_by_operation = Arc::clone(&completed);
    let operation = async move {
        gate.await.expect("send-loop gate released");
        completed_by_operation.store(true, Ordering::Release);
    };
    let operation = std::pin::pin!(operation);
    let mut send_loop = Box::pin(run_until_close(&mut close, operation));

    assert!(
        futures_util::poll!(&mut send_loop).is_pending(),
        "send loop must first be pending"
    );
    assert!(signal.request_close(CloseReason::Shutdown));
    release.send(()).expect("make socket work ready");

    assert_eq!(send_loop.await, Some(Some(CloseReason::Shutdown)));
    assert!(
        !completed.load(Ordering::Acquire),
        "an already-requested close must cancel simultaneously-ready socket work"
    );
}

#[tokio::test(start_paused = true)]
async fn inbound_read_without_deadline_remains_enabled_after_time_advances() {
    let (_signal, mut close) = ConnectionCloseSignal::channel();
    let (release, read) = tokio::sync::oneshot::channel();
    let policy = InboundDeadline::for_connection(true, Instant::now(), 10, None, 0);
    assert_eq!(policy.at, None);
    let mut timer = InboundDeadlineTimer::new();
    let mut unbounded = Box::pin(policy.read(&mut close, &mut timer, read));

    assert!(
        futures_util::poll!(&mut unbounded).is_pending(),
        "read must first be observed pending"
    );
    tokio::time::advance(Duration::from_secs(86_400)).await;
    release.send(()).expect("release inbound frame");

    assert!(
        matches!(unbounded.await, InboundRead::Completed(Ok(()))),
        "disabled idle enforcement must not synthesize a deadline"
    );
}

#[tokio::test]
async fn inbound_timeout_kinds_pin_expected_close_reason_and_error() {
    for (kind, close_reason, error_code, expected_message) in [
        (
            InboundDeadlineKind::Authentication,
            CloseReason::AuthTimeout,
            ErrorCode::AuthenticationTimeout,
            "Authentication timeout - must authenticate within 7 seconds",
        ),
        (
            InboundDeadlineKind::Idle,
            CloseReason::IdleTimeout,
            ErrorCode::ConnectionIdleTimeout,
            "Idle timeout - no messages received for 7 seconds",
        ),
    ] {
        assert_eq!(kind.close_reason(), close_reason);
        assert_eq!(kind.error_code(), error_code);
        assert_eq!(kind.error_message(7), expected_message);

        let (signal, listener) = ConnectionCloseSignal::channel();
        let (tx, mut rx) = outbound_queue::channel(2, 2);
        let policy = InboundDeadline {
            at: Some(Instant::now()),
            kind,
            timeout_secs: 7,
        };
        policy.expire(&tx, &signal, &PlayerId::from_u128(1));
        assert_eq!(listener.requested_reason(), Some(close_reason));
        let farewell = rx
            .try_recv()
            .expect("timeout farewell must be queued synchronously");
        let crate::coordination::outbound_queue::OutboundPayload::Message(message) =
            farewell.payload
        else {
            panic!("{kind:?}: timeout farewell must be a server message");
        };
        let ServerMessage::Error {
            message,
            error_code: observed_code,
        } = message.as_ref()
        else {
            panic!("{kind:?}: timeout farewell must use ServerMessage::Error");
        };
        assert_eq!(
            message, expected_message,
            "{kind:?}: production timeout handler must preserve exact text"
        );
        assert_eq!(
            *observed_code,
            Some(error_code),
            "{kind:?}: production timeout handler must preserve exact error code"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn ping_write_expiry_clears_probe_and_preserves_reason_ownership() {
    for (reason, expected_metric) in [
        (CloseReason::ActivityTimeout, 0),
        (CloseReason::SlowConsumer, 1),
    ] {
        for (advance_by, context) in [
            (Duration::from_millis(10), "exact deadline"),
            (Duration::from_millis(11), "after deadline"),
        ] {
            let server = test_server().await;
            let (close, close_listener) = ConnectionCloseSignal::channel();
            let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
            let nonce = 7;
            let started_at = Instant::now();
            assert_eq!(begin_ping_probe(&probe_state, 0, nonce, started_at), Ok(()));
            let (release, gate) = tokio::sync::oneshot::channel();
            let completed = Arc::new(AtomicBool::new(false));
            let completed_by_write = Arc::clone(&completed);
            let write = async move {
                gate.await.expect("Ping-write gate released");
                completed_by_write.store(true, Ordering::Release);
                Ok::<(), ()>(())
            };
            let mut ping_write = Box::pin(complete_ping_write(
                started_at,
                Duration::from_millis(10),
                reason,
                write,
                &probe_state,
                nonce,
                &close,
                &server,
            ));

            assert!(
                futures_util::poll!(&mut ping_write).is_pending(),
                "{reason:?}, {context}: Ping write must first be pending"
            );
            tokio::time::advance(advance_by).await;
            release.send(()).expect("make Ping write ready");

            assert!(
                matches!(ping_write.await, Err(PingWriteFailure::DeadlineElapsed)),
                "{reason:?}, {context}: Ping must expire through the production seam"
            );
            assert!(
                !completed.load(Ordering::Acquire),
                "{reason:?}, {context}: expired Ping send must be cancelled"
            );
            assert!(
                probe_state.borrow().active.is_none(),
                "{reason:?}, {context}: expired Ping probe must be cleared"
            );
            assert_eq!(
                close_listener.requested_reason(),
                Some(reason),
                "{reason:?}, {context}: policy-selected close reason must win"
            );
            assert_eq!(
                server
                    .metrics()
                    .websocket_slow_consumer_disconnects
                    .load(Ordering::Relaxed),
                expected_metric,
                "{reason:?}, {context}: only close 4002 increments the slow-consumer metric"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn ping_write_completes_strictly_before_deadline_and_keeps_probe_active() {
    let server = test_server().await;
    let (close, close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let nonce = 7;
    let started_at = Instant::now();
    assert_eq!(begin_ping_probe(&probe_state, 0, nonce, started_at), Ok(()));
    let (release, gate) = tokio::sync::oneshot::channel();
    let mut ping_write = Box::pin(complete_ping_write(
        started_at,
        Duration::from_millis(10),
        CloseReason::ActivityTimeout,
        async move {
            gate.await.expect("Ping-write gate released");
            Ok::<(), ()>(())
        },
        &probe_state,
        nonce,
        &close,
        &server,
    ));

    assert!(
        futures_util::poll!(&mut ping_write).is_pending(),
        "Ping write must first be pending"
    );
    tokio::time::advance(Duration::from_millis(9)).await;
    release.send(()).expect("make Ping write ready");

    let timing = ping_write.await.expect("just-before Ping write succeeds");
    assert_eq!(timing.completed_at, Instant::now());
    assert!(
        probe_state.borrow().active.is_some(),
        "successful Ping write keeps the probe active for Pong resolution"
    );
    assert_eq!(close_listener.requested_reason(), None);
}

#[tokio::test]
async fn ping_socket_error_clears_probe_and_requests_policy_reason() {
    let server = test_server().await;
    let (close, close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let nonce = 7;
    let started_at = Instant::now();
    assert_eq!(begin_ping_probe(&probe_state, 0, nonce, started_at), Ok(()));

    let result = complete_ping_write(
        started_at,
        Duration::from_secs(1),
        CloseReason::ActivityTimeout,
        async { Err::<(), _>("socket closed") },
        &probe_state,
        nonce,
        &close,
        &server,
    )
    .await;

    assert!(matches!(
        result,
        Err(PingWriteFailure::Socket("socket closed"))
    ));
    assert!(probe_state.borrow().active.is_none());
    assert_eq!(
        close_listener.requested_reason(),
        Some(CloseReason::ActivityTimeout)
    );
}

#[test]
fn ping_probe_state_distinguishes_skip_pong_activity_and_timeout() {
    let (state, _updates) = lite_watch::channel(PingProbeState::default());
    let started_at = Instant::now();
    let deadline_at = started_at + Duration::from_millis(10);

    let activity = InboundProbeActivityGuard::begin(&state, started_at);
    assert_eq!(begin_ping_probe(&state, 0, 1, started_at), Err(1));
    drop(activity);

    assert_eq!(begin_ping_probe(&state, 1, 2, started_at), Ok(()));
    assert!(!try_record_matching_pong(
        &state,
        99,
        started_at + Duration::from_millis(1)
    ));
    assert!(try_record_matching_pong(
        &state,
        2,
        started_at + Duration::from_millis(2)
    ));
    let activity = InboundProbeActivityGuard::begin(&state, started_at + Duration::from_millis(3));
    assert_eq!(
        resolve_ping_probe(&state, 2, deadline_at, false),
        Some(PingProbeResolution::MatchingPong(Duration::from_millis(2))),
        "the first valid probe evidence must win"
    );
    drop(activity);

    assert_eq!(begin_ping_probe(&state, 2, 3, started_at), Ok(()));
    let activity = InboundProbeActivityGuard::begin(&state, started_at + Duration::from_millis(4));
    assert_eq!(
        resolve_ping_probe(&state, 3, deadline_at, false),
        Some(PingProbeResolution::InboundActivity { generation: 3 })
    );
    drop(activity);

    assert_eq!(begin_ping_probe(&state, 3, 4, started_at), Ok(()));
    assert_eq!(
        resolve_ping_probe(&state, 4, deadline_at, true),
        Some(PingProbeResolution::TimedOut)
    );
}

/// #1941: only the writer waits on probe-state changes, and only while a
/// probe is active. Activity without an active probe updates the state
/// silently; activity during a probe still wakes the waiter.
#[test]
fn ping_probe_state_active_probe_is_boxed() {
    assert!(
        std::mem::size_of::<PingProbeState>() <= 32,
        "idle ping probe state grew past 32 bytes"
    );
}

#[test]
fn probe_activity_wakes_the_writer_only_during_a_probe() {
    let (state, mut updates) = lite_watch::channel(PingProbeState::default());
    let at = Instant::now();

    let activity = InboundProbeActivityGuard::begin(&state, at);
    assert!(!updates.has_changed().unwrap(), "inbound begin, no probe");
    drop(activity);
    assert!(!updates.has_changed().unwrap(), "inbound end, no probe");
    record_outbound_probe_activity(&state, at);
    assert!(!updates.has_changed().unwrap(), "outbound, no probe");
    {
        let seen = updates.borrow_and_update();
        assert_eq!(seen.inbound_generation, 1, "the silent update is kept");
        assert_eq!(seen.outbound_generation, 1, "the silent update is kept");
        assert!(!seen.inbound_processing, "the silent update is kept");
    }

    assert_eq!(begin_ping_probe(&state, 1, 7, at), Ok(()));
    updates.borrow_and_update();
    record_outbound_probe_activity(&state, at + Duration::from_millis(1));
    assert!(updates.has_changed().unwrap(), "outbound during a probe");
    updates.borrow_and_update();
    let activity = InboundProbeActivityGuard::begin(&state, at + Duration::from_millis(2));
    assert!(updates.has_changed().unwrap(), "inbound during a probe");
    updates.borrow_and_update();
    drop(activity);
    assert!(updates.has_changed().unwrap(), "inbound end during a probe");
}

#[test]
fn ping_probe_deadline_is_inclusive_and_late_evidence_cannot_satisfy_it() {
    let (state, _updates) = lite_watch::channel(PingProbeState::default());
    let started_at = Instant::now();
    let deadline_at = started_at + Duration::from_millis(5);

    assert_eq!(begin_ping_probe(&state, 0, 7, started_at), Ok(()));
    assert!(try_record_matching_pong(&state, 7, deadline_at));
    assert_eq!(
        resolve_ping_probe(&state, 7, deadline_at, true),
        Some(PingProbeResolution::MatchingPong(Duration::from_millis(5)))
    );

    assert_eq!(begin_ping_probe(&state, 0, 8, started_at), Ok(()));
    assert!(try_record_matching_pong(
        &state,
        8,
        deadline_at + Duration::from_nanos(1)
    ));
    assert_eq!(
        resolve_ping_probe(&state, 8, deadline_at, true),
        Some(PingProbeResolution::TimedOut)
    );

    assert_eq!(begin_ping_probe(&state, 0, 9, started_at), Ok(()));
    record_outbound_probe_activity(&state, deadline_at);
    record_outbound_probe_activity(&state, deadline_at + Duration::from_nanos(1));
    assert_eq!(
        resolve_ping_probe(&state, 9, deadline_at, true),
        Some(PingProbeResolution::OutboundActivity { generation: 2 }),
        "the first outbound evidence must stay latched when a late write follows it"
    );

    assert_eq!(begin_ping_probe(&state, 0, 10, started_at), Ok(()));
    record_outbound_probe_activity(&state, deadline_at + Duration::from_nanos(1));
    assert_eq!(
        resolve_ping_probe(&state, 10, deadline_at, true),
        Some(PingProbeResolution::TimedOut),
        "late-only outbound progress cannot satisfy the expired probe"
    );
}

#[tokio::test(start_paused = true)]
async fn stalled_write_cannot_delay_pong_timeout_close() {
    let server = test_server().await;
    let (probe_state, _updates) = lite_watch::channel(PingProbeState::default());
    let mut ping = PingLoop::start(&probe_state, 10).expect("ping loop");
    let started_at = Instant::now();
    assert_eq!(begin_ping_probe(&probe_state, 0, 7, started_at), Ok(()));
    ping.pong_sleep = Some(Box::pin(tokio::time::sleep_until(
        started_at + Duration::from_secs(5),
    )));
    let (close_signal, _listener) = ConnectionCloseSignal::channel();
    let player_id = ClientLifecycle::for_test(PlayerId::new_v4());
    let (result, ()) = tokio::join!(
        write_with_pong_watch(
            Box::pin(std::future::pending::<()>()),
            &mut ping,
            &probe_state,
            &player_id,
            &server,
            &close_signal,
        ),
        async {
            tokio::time::advance(Duration::from_secs(5)).await;
        }
    );
    assert!(result.is_none(), "the stalled write must be cancelled");
    assert_eq!(
        close_signal.requested_reason(),
        Some(CloseReason::ActivityTimeout)
    );
}

#[tokio::test(start_paused = true)]
async fn probe_activity_during_a_write_keeps_the_write_and_clears_the_probe() {
    let server = test_server().await;
    let (probe_state, _updates) = lite_watch::channel(PingProbeState::default());
    let mut ping = PingLoop::start(&probe_state, 10).expect("ping loop");
    let started_at = Instant::now();
    assert_eq!(begin_ping_probe(&probe_state, 0, 8, started_at), Ok(()));
    ping.pong_sleep = Some(Box::pin(tokio::time::sleep_until(
        started_at + Duration::from_secs(5),
    )));
    let (close_signal, _listener) = ConnectionCloseSignal::channel();
    let player_id = ClientLifecycle::for_test(PlayerId::new_v4());
    let release = Arc::new(tokio::sync::Notify::new());
    let write_release = Arc::clone(&release);
    let write = Box::pin(async move {
        write_release.notified().await;
        42usize
    });
    let (result, ()) = tokio::join!(
        write_with_pong_watch(
            write,
            &mut ping,
            &probe_state,
            &player_id,
            &server,
            &close_signal,
        ),
        async {
            tokio::task::yield_now().await;
            record_outbound_probe_activity(&probe_state, Instant::now());
            release.notify_one();
        }
    );
    assert_eq!(result, Some(42));
    assert_eq!(close_signal.requested_reason(), None);
    assert!(ping.pong_deadline().is_none());
}

#[test]
fn ping_probe_nonces_never_use_idle_sentinel() {
    for _ in 0..1_024 {
        assert_ne!(random_ping_nonce(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn extreme_idle_timeout_does_not_become_immediate_expiry() {
    let deadline = InboundDeadline::for_connection(
        true,
        Instant::now(),
        10,
        Some(Duration::from_secs(u64::MAX)),
        u64::MAX,
    );

    assert_eq!(
        deadline.at, None,
        "an unrepresentable positive idle timeout is beyond the process lifetime"
    );
    assert_eq!(deadline.kind, InboundDeadlineKind::Idle);

    let (_close_signal, mut close) = ConnectionCloseSignal::channel();
    let mut timer = InboundDeadlineTimer::new();
    assert_eq!(
        deadline.read(&mut close, &mut timer, async { 7 }).await,
        InboundRead::Completed(7),
        "the production inbound-read seam must still accept ready input"
    );
}

#[test]
fn extreme_deadlines_do_not_invert_into_immediate_expiry() {
    let start = Instant::now();
    let unrepresentable = Duration::from_secs(u64::MAX);

    assert!(
        checked_deadline(start, unrepresentable) > start,
        "an unrepresentable positive duration is beyond the process lifetime, \
             not already expired"
    );
    assert_eq!(
        checked_deadline(start, Duration::from_secs(30)),
        start + Duration::from_secs(30),
        "representable deadlines keep their exact absolute instant"
    );
}

#[test]
fn ping_write_timeout_uses_delivery_budget_after_outbound_progress() {
    let max_sojourn = Duration::from_secs(15);
    let slow_consumer_timeout = Duration::from_secs(5);
    assert_eq!(
        ping_write_timeout_policy(false, max_sojourn, slow_consumer_timeout),
        (SERVER_PING_WRITE_TIMEOUT, CloseReason::ActivityTimeout),
        "an idle probe retains the prompt transport-liveness timeout"
    );
    assert_eq!(
        ping_write_timeout_policy(true, max_sojourn, slow_consumer_timeout),
        (slow_consumer_timeout, CloseReason::SlowConsumer),
        "a Ping behind progressing application output must inherit the delivery boundary"
    );
    assert_eq!(
        ping_write_timeout_policy(true, Duration::from_secs(3), slow_consumer_timeout,),
        (Duration::from_secs(3), CloseReason::SlowConsumer),
        "maximum sojourn remains the owner when it is the earlier delivery boundary"
    );
}

#[test]
fn negotiate_capabilities_v2_is_relay_only_even_if_p2p_advertised() {
    // A connection negotiated below v3 must be relay-only regardless of what
    // it advertised — P2P is a v3+ upgrade and must not leak to a v2 peer.
    let (transports, topologies) = negotiate_capabilities(
        2,
        Some(vec![Transport::WebRtc, Transport::Direct]),
        Some(vec![Topology::Mesh, Topology::Host]),
    );
    assert_eq!(transports, vec![Transport::Relay]);
    assert_eq!(topologies, vec![Topology::Relay]);
}

#[test]
fn negotiate_capabilities_v3_forces_relay_floor_and_dedups() {
    // Client advertised P2P but omitted Relay and repeated WebRtc: Relay is
    // forced in, duplicates removed, preference order preserved.
    let (transports, topologies) = negotiate_capabilities(
        3,
        Some(vec![
            Transport::WebRtc,
            Transport::Direct,
            Transport::WebRtc,
        ]),
        Some(vec![Topology::Mesh, Topology::Mesh]),
    );
    assert_eq!(
        transports,
        vec![Transport::WebRtc, Transport::Direct, Transport::Relay]
    );
    assert_eq!(topologies, vec![Topology::Mesh, Topology::Relay]);
}

#[test]
fn negotiate_capabilities_v3_defaults_to_relay_when_unspecified() {
    let (transports, topologies) = negotiate_capabilities(3, None, None);
    assert_eq!(transports, vec![Transport::Relay]);
    assert_eq!(topologies, vec![Topology::Relay]);
}

/// #1464: check version isolation, relay insertion, first occurrence, and axis wiring.
#[test]
#[cfg_attr(miri, ignore)]
fn negotiate_capabilities_matches_first_occurrence_contract() {
    let mut offers = vec![None];
    for length in 0_u32..=4 {
        for mut encoded in 0..3_usize.pow(length) {
            let mut offer = Vec::new();
            for _ in 0..length {
                offer.push(encoded % 3);
                encoded /= 3;
            }
            offers.push(Some(offer));
        }
    }
    let transports = [Transport::Relay, Transport::Direct, Transport::WebRtc];
    let topologies = [Topology::Relay, Topology::Host, Topology::Mesh];
    let expected_indices = |version: u16, offer: &Option<Vec<usize>>| {
        if version < 3 {
            return vec![0];
        }
        let input = offer.as_deref().unwrap_or_default();
        let mut positions: Vec<_> = (0..3)
            .filter_map(|axis| {
                input
                    .iter()
                    .position(|value| *value == axis)
                    .or_else(|| (axis == 0).then_some(input.len()))
                    .map(|position| (position, axis))
            })
            .collect();
        positions.sort_unstable();
        positions.into_iter().map(|(_, axis)| axis).collect()
    };
    for version in [0, 1, 2, 3, 4, u16::MAX] {
        for transport_offer in &offers {
            for topology_offer in &offers {
                let actual = negotiate_capabilities(
                    version,
                    transport_offer
                        .as_ref()
                        .map(|items| items.iter().map(|index| transports[*index]).collect()),
                    topology_offer
                        .as_ref()
                        .map(|items| items.iter().map(|index| topologies[*index]).collect()),
                );
                let expected = (
                    expected_indices(version, transport_offer)
                        .into_iter()
                        .map(|index| transports[index])
                        .collect::<Vec<_>>(),
                    expected_indices(version, topology_offer)
                        .into_iter()
                        .map(|index| topologies[index])
                        .collect::<Vec<_>>(),
                );
                assert_eq!(
                        actual, expected,
                        "version={version} transports={transport_offer:?} topologies={topology_offer:?}"
                    );
            }
        }
    }
}

#[test]
fn reserved_room_operation_capability_requires_explicit_negotiation() {
    let compatibility = vec![
        "sdk_feature".to_string(),
        ROOM_OPERATION_IDS_CAPABILITY.to_string(),
        ROOM_OPERATION_IDS_CAPABILITY.to_string(),
    ];
    assert_eq!(
        protocol_info_capabilities(compatibility.clone(), false, false, false, false, 2),
        vec!["sdk_feature"],
        "a compatibility manifest cannot pre-enable a reserved wire extension"
    );
    assert_eq!(
        protocol_info_capabilities(compatibility, true, false, false, false, 2),
        vec![
            "sdk_feature".to_string(),
            ROOM_OPERATION_IDS_CAPABILITY.to_string()
        ],
        "explicit negotiation advertises the reserved token exactly once"
    );
}

#[test]
fn compact_capability_requires_explicit_negotiation() {
    let manifest = vec![
        "sdk_feature".to_string(),
        COMPACT_GAME_DATA_CAPABILITY.to_string(),
    ];
    assert_eq!(
        protocol_info_capabilities(manifest.clone(), false, false, false, false, 3),
        vec![
            "sdk_feature".to_string(),
            SPECTATOR_RELAY_CAPABILITY.to_string()
        ],
        "a compatibility manifest cannot pre-enable compact frames"
    );
    assert_eq!(
        protocol_info_capabilities(manifest, false, false, true, false, 3),
        vec![
            "sdk_feature".to_string(),
            SPECTATOR_RELAY_CAPABILITY.to_string(),
            COMPACT_GAME_DATA_CAPABILITY.to_string()
        ],
        "negotiation echoes the token exactly once"
    );
}

#[test]
fn codec_capability_requires_explicit_negotiation() {
    let manifest = vec![
        "sdk_feature".to_string(),
        GAME_DATA_CODECS_CAPABILITY.to_string(),
    ];
    assert_eq!(
        protocol_info_capabilities(manifest.clone(), false, false, true, false, 3),
        vec![
            "sdk_feature".to_string(),
            SPECTATOR_RELAY_CAPABILITY.to_string(),
            COMPACT_GAME_DATA_CAPABILITY.to_string()
        ],
        "a compatibility manifest cannot pre-enable codecs"
    );
    assert_eq!(
        protocol_info_capabilities(manifest, false, false, true, true, 3),
        vec![
            "sdk_feature".to_string(),
            SPECTATOR_RELAY_CAPABILITY.to_string(),
            COMPACT_GAME_DATA_CAPABILITY.to_string(),
            GAME_DATA_CODECS_CAPABILITY.to_string()
        ],
        "negotiation echoes the token exactly once"
    );
}

#[test]
fn codec_negotiation_needs_every_condition() {
    let all = GameDataCodecSet::all();
    let ids: &[u8] = &[0, 1, 2, 7, 1];
    assert_eq!(negotiate_game_data_codecs(true, true, true, Some(ids)), all);
    for (enabled, compact, requested) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        assert!(
            negotiate_game_data_codecs(enabled, compact, requested, Some(ids)).is_empty(),
            "enabled={enabled} compact={compact} requested={requested}"
        );
    }
    assert!(negotiate_game_data_codecs(true, true, true, None).is_empty());
    assert!(negotiate_game_data_codecs(true, true, true, Some(&[2, 3])).is_empty());
    assert_eq!(
        negotiate_game_data_codecs(true, true, true, Some(&[1])),
        GameDataCodecSet::EMPTY.with(crate::protocol::compact::GameDataCodec::ZstdStream)
    );
}

#[test]
fn spectator_relay_capability_is_server_owned_and_v3_only() {
    for version in [2, 3, 4] {
        let result = protocol_info_capabilities(
            vec![
                "sdk_feature".into(),
                SPECTATOR_RELAY_CAPABILITY.into(),
                SPECTATOR_RELAY_CAPABILITY.into(),
            ],
            false,
            false,
            false,
            false,
            version,
        );
        assert_eq!(
            result
                .iter()
                .filter(|s| s.as_str() == SPECTATOR_RELAY_CAPABILITY)
                .count(),
            usize::from(version >= 3)
        );
        assert_eq!(result.first().map(String::as_str), Some("sdk_feature"));
    }
}

#[test]
fn dedup_preserving_order_drops_non_adjacent_repeats() {
    // Non-adjacent duplicates (the case `Vec::dedup` misses) are removed,
    // first-occurrence order is preserved.
    let mut transports = vec![
        Transport::WebRtc,
        Transport::Relay,
        Transport::WebRtc,
        Transport::Direct,
        Transport::Relay,
    ];
    dedup_preserving_order(&mut transports);
    assert_eq!(
        transports,
        vec![Transport::WebRtc, Transport::Relay, Transport::Direct]
    );

    // Already-unique and empty inputs are unchanged.
    let mut unique = vec![Topology::Relay, Topology::Mesh, Topology::Host];
    dedup_preserving_order(&mut unique);
    assert_eq!(
        unique,
        vec![Topology::Relay, Topology::Mesh, Topology::Host]
    );

    let mut empty: Vec<Transport> = Vec::new();
    dedup_preserving_order(&mut empty);
    assert!(empty.is_empty());
}

#[tokio::test]
async fn final_close_reason_prefers_current_shutdown_after_older_wake_reason() {
    let (signal, mut listener) = ConnectionCloseSignal::channel();

    assert!(signal.request_close(CloseReason::ActivityTimeout));
    let observed_reason =
        closed_with_timeout(&mut listener, "initial activity-timeout close").await;
    assert_eq!(observed_reason, Some(CloseReason::ActivityTimeout));

    assert!(
        signal.request_close(CloseReason::Shutdown),
        "shutdown drain must be able to supersede an earlier lifecycle reason"
    );

    assert_eq!(
        resolve_final_close_reason(observed_reason, &listener),
        Some(CloseReason::Shutdown),
        "the close frame must use the current shutdown reason, not the older wake reason"
    );
}

#[tokio::test]
async fn close_frame_reason_prefers_shutdown_started_after_reason_resolution() {
    let server = EnhancedGameServer::new(
        ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .expect("failed to construct test server");

    assert_eq!(
        close_frame_reason_for_server(Some(CloseReason::ActivityTimeout), &server),
        CloseReason::ActivityTimeout
    );

    assert!(
        server.begin_shutdown_drain().started_by_this_call,
        "test must transition the server into draining"
    );

    assert_eq!(
        close_frame_reason_for_server(Some(CloseReason::ActivityTimeout), &server),
        CloseReason::Shutdown,
        "shutdown drain that starts during final flush must still own the close frame"
    );
    assert_eq!(
        close_frame_reason_for_server(None, &server),
        CloseReason::Shutdown,
        "plain unregistration also becomes shutdown once drain is active"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn test_websocket_connection() {
    // Add overall test timeout to prevent infinite hanging
    let test_result = tokio::time::timeout(
        tokio::time::Duration::from_secs(30),
        test_websocket_connection_impl(),
    )
    .await;

    match test_result {
        Ok(Ok(_)) => {} // Test completed successfully
        // A failed setup/exchange MUST fail the test loudly — never a silent
        // `return` that lets CI pass while the server never became reachable.
        Ok(Err(error)) => panic!("websocket connection test failed: {error:#}"),
        Err(_) => panic!("Test timed out after 30 seconds"),
    }
}

/// A connection's supervisor, send and receive tasks live as long as the
/// connection, and most of that time they wait. A future reserves room for
/// everything it awaits inline, and an `async fn` for its arguments, so these
/// tasks box their large, brief awaits (the write path, the handling of each
/// received frame, the Authenticate step, the close sequence, the setup and
/// teardown steps, and the batch receive and report flush timer that most
/// connections never use), the supervisor takes its arguments in a box, the
/// token-binding handshake is boxed, and the writer's sojourn guard takes its
/// timer pinned (#2019). The Ping schedule and probe state live in one small
/// box owned by the writer (#636). The receive task boxes a whole frame, not
/// each handler: a frame's own locals live across its handler's awaits, and a
/// box per handler would leave them in the task's state. The close wait and
/// the watch wait keep `self` once, and the tasks read settings that only a
/// rare step uses where that step runs. A queued row boxes its rare delivery
/// report, so the writer's select holds 112 bytes for its received row
/// instead of 208.
///
/// Tokio keeps each task in a cell that it rounds up to 128 bytes, so a few
/// bytes can decide a whole step. In a release build with the pinned toolchain
/// the supervisor, send and receive cells are 896, 1,408 and 768 bytes
/// (check with `RUSTC_BOOTSTRAP=1 cargo rustc --release -- -Zprint-type-sizes`;
/// nightly lays futures out differently).
///
/// The ceilings are for test builds, which make larger futures than release
/// builds. With every await inline, a test build made the supervisor, send
/// and receive futures 14,200, 6,648 and 4,736 bytes, with the first boxes
/// 7,216, 2,128 and 2,800 bytes, and with a box per handler 4,832, 1,928
/// and 1,648 bytes. The ceilings below keep them bounded.
#[tokio::test(flavor = "multi_thread")]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn long_lived_connection_task_futures_stay_small() {
    const CEILINGS: [(LongLivedTask, usize); 3] = [
        (LongLivedTask::Supervisor, 3_300),
        (LongLivedTask::Send, 1_400),
        (LongLivedTask::Receive, 800),
    ];
    let request_id =
        tokio::time::timeout(Duration::from_secs(30), test_websocket_connection_impl())
            .await
            .expect("connection test timed out after 30 s")
            .expect("connection test failed");
    let (_, sizes) = LONG_LIVED_TASK_FUTURE_BYTES
        .remove(&request_id)
        .expect("the connection recorded its tasks");
    for (task, ceiling) in CEILINGS {
        let size = sizes[task as usize];
        assert!(size > 0, "the connection did not spawn its {task:?} task");
        assert!(
            size <= ceiling,
            "the {task:?} task's future is {size} bytes, over its {ceiling}-byte ceiling: \
                 box the large, brief awaits it holds inline"
        );
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn pending_http_upgrade_remains_tracked_during_drain() {
    assert_pending_http_upgrade_releases_drain(false).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn failed_http_upgrade_releases_drain_tracking() {
    assert_pending_http_upgrade_releases_drain(true).await;
}

async fn assert_pending_http_upgrade_releases_drain(fail_upgrade: bool) {
    let server = test_server().await;
    let response_ready = Arc::new(tokio::sync::Notify::new());
    let release_response = Arc::new(tokio::sync::Notify::new());
    let app = axum::Router::new()
        .route("/v3/ws", super::super::routes::websocket_route_v3("*"))
        .with_state(Arc::clone(&server))
        .layer(axum::middleware::from_fn({
            let response_ready = Arc::clone(&response_ready);
            let release_response = Arc::clone(&release_response);
            move |request, next: axum::middleware::Next| {
                let response_ready = Arc::clone(&response_ready);
                let release_response = Arc::clone(&release_response);
                async move {
                    let response = next.run(request).await;
                    if response.status() == axum::http::StatusCode::SWITCHING_PROTOCOLS {
                        response_ready.notify_one();
                        release_response.notified().await;
                    }
                    response
                }
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind upgrade listener");
    let addr = listener.local_addr().expect("listener address");
    let serve_task = tokio::spawn(async move {
        if fail_upgrade {
            // A plain Hyper connection sends the response but cannot
            // fulfill OnUpgrade without its upgrade adapter.
            let (stream, peer_addr) = listener.accept().await.expect("accept HTTP connection");
            let app = app.layer(axum::Extension(axum::extract::ConnectInfo(peer_addr)));
            hyper::server::conn::http1::Builder::new()
                .serve_connection(
                    hyper_util::rt::TokioIo::new(stream),
                    hyper_util::service::TowerToHyperService::new(app),
                )
                .await
                .expect("serve HTTP without handing off the transport");
        } else {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve upgrade route");
        }
    });
    let mut connect = tokio::spawn(connect_async(format!("ws://{addr}/v3/ws")));
    let limit = Duration::from_secs(5);
    tokio::select! {
        ready = tokio::time::timeout(limit, response_ready.notified()) => {
            ready.expect("handler prepared its upgrade response");
        }
        outcome = &mut connect => panic!("upgrade completed before reaching the hold: {outcome:?}"),
    }

    assert!(
        server.has_active_socket_tasks(),
        "the accepted HTTP upgrade must count before the socket handler starts"
    );
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let drain = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            crate::server::run_drain_choreography(&server, shutdown_tx).await;
        })
    };
    shutdown_rx
        .wait_for(|started| *started)
        .await
        .expect("drain starts before the held upgrade is released");
    assert!(!drain.is_finished(), "drain waits for the accepted upgrade");
    release_response.notify_one();
    let (mut client, _) = tokio::time::timeout(limit, connect)
        .await
        .expect("held upgrade completes")
        .expect("connect task succeeds")
        .expect("client receives the upgrade response");
    if !fail_upgrade {
        let message = tokio::time::timeout(limit, client.next())
            .await
            .expect("pending upgrade receives a shutdown close")
            .expect("socket delivers close before EOF")
            .expect("receive shutdown close");
        let TungsteniteMessage::Close(Some(close)) = message else {
            panic!("expected shutdown close, got {message:?}");
        };
        assert_eq!(u16::from(close.code), 4000);
        assert_eq!(close.reason, "server_shutdown");
    }
    tokio::time::timeout(limit, drain)
        .await
        .expect("completed upgrade releases the drain")
        .expect("drain task succeeds");
    assert!(!server.has_active_socket_tasks());
    let upgrades = server
        .metrics()
        .snapshot()
        .await
        .connections
        .websocket_upgrades;
    assert_eq!(upgrades.failed_after_accept, u64::from(fail_upgrade));
    if fail_upgrade {
        serve_task.await.expect("HTTP connection ends");
    } else {
        serve_task.abort();
        assert!(serve_task.await.unwrap_err().is_cancelled());
    }
}

// Returns `Result` so EVERY setup/exchange failure propagates and fails the
// test (the wrapper panics on `Err`). A bare `return` here would let a broken
// server silently pass CI — the exact regression this shape prevents (and the
// `tests/loud_test_failures_scan.rs` guard enforces repo-wide).
/// Returns the connection's request id, from the upgrade response.
async fn test_websocket_connection_impl() -> anyhow::Result<String> {
    use anyhow::Context as _;

    // Start test server
    let addr: SocketAddr = "127.0.0.1:0".parse().context("parse test address")?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .context("bind test listener")?;
    let addr = listener
        .local_addr()
        .context("read local listener address")?;

    let game_server = EnhancedGameServer::new(
        ServerConfig::default(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        DatabaseConfig::InMemory,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await
    .context("create game server")?;
    // Shut the server down at the end instead of leaving it running.
    // Aborting the serve task alone is not enough: the upgraded WebSocket
    // handler is its own task holding room, queue, and reconnection state,
    // so the whole server stays live and LeakSanitizer intermittently
    // reports all of it at process exit (issue #209 — 29 allocations
    // spanning `EnhancedGameServer::new`, `handle_join_room`,
    // `handle_socket`, and `register_disconnection`, all of it this one
    // server). This mirrors `RunningTestServer::shutdown` in
    // tests/test_helpers.rs, which integration tests already use and whose
    // `Drop` asserts it was called.
    let server_for_shutdown = std::sync::Arc::clone(&game_server);
    let app = super::super::routes::create_router("http://localhost:3000").with_state(game_server);

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        if let Err(e) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await
        {
            tracing::error!("Test server failed: {}", e);
        }
    });

    // Every `?` below must still reach the teardown, so the exchange runs
    // inside its own future and its result is returned after the abort.
    let exchange: anyhow::Result<String> = async {
        // Poll the server until it accepts a WebSocket connection, rather than a
        // fixed startup sleep (zero-flakiness policy, .llm/context-testing.md): a
        // fixed sleep flakes when an oversubscribed runner has not bound the
        // listener yet. The happy path connects on the first attempt (typically
        // within a few ms of the spawn); the generous deadline only bites under
        // pathological load.
        let url = format!("ws://{addr}/ws");
        let ready_deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);
        let (ws_stream, upgrade_response) = loop {
            match tokio::time::timeout(tokio::time::Duration::from_secs(5), connect_async(&url))
                .await
            {
                Ok(Ok((stream, response))) => break (stream, response),
                outcome => {
                    anyhow::ensure!(
                        tokio::time::Instant::now() < ready_deadline,
                        "WebSocket server did not become ready within 30s: {outcome:?}"
                    );
                    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
                }
            }
        };
        let request_id = upgrade_response
            .headers()
            .get(crate::websocket::WEBSOCKET_REQUEST_ID_HEADER)
            .context("the upgrade response names its request id")?
            .to_str()
            .context("read the request id")?
            .to_owned();
        let (mut ws_sender, mut ws_receiver) = ws_stream.split();

        // Send join room message
        let join_message = ClientMessage::JoinRoom {
            game_name: "test_game".to_string(),
            room_code: None,
            player_name: "TestPlayer".to_string(),
            max_players: Some(4),
            supports_authority: Some(true),
            relay_transport: None,

            password: None,
            join_only: None,
        };

        let json_message =
            serde_json::to_string(&join_message).context("serialize join message")?;
        ws_sender
            .send(TungsteniteMessage::Text(json_message.into()))
            .await
            .context("send join message")?;

        // Receive response with timeout — propagate the elapsed, closed-stream,
        // and transport-error cases instead of swallowing any of them.
        let msg = tokio::time::timeout(tokio::time::Duration::from_secs(5), ws_receiver.next())
            .await
            .context("timed out waiting for join response after 5s")?
            .context("websocket closed before sending a join response")?
            .context("receive websocket message")?;

        let TungsteniteMessage::Text(text) = msg else {
            anyhow::bail!("expected a Text websocket frame, got {msg:?}");
        };
        let server_message: ServerMessage =
            serde_json::from_str(&text).context("deserialize server message")?;
        match server_message {
            ServerMessage::RoomJoined(_) => Ok(request_id),
            ServerMessage::RoomJoinFailed { reason, .. } => {
                anyhow::bail!("room join failed: {reason}")
            }
            other => anyhow::bail!("unexpected server message: {other:?}"),
        }
    }
    .await;

    // Teardown, in the same order as `RunningTestServer::shutdown`: stop
    // accepting, close registered connections, wait for their handler tasks
    // to actually finish, then join the serve task. Dropping the client
    // sockets above is not sufficient on its own — the server-side handler
    // has to observe the close and unwind before its state is released.
    let settle = crate::websocket::registered_connection_shutdown_settle_timeout();
    let _drain = server_for_shutdown.begin_shutdown_drain();
    let _ = shutdown_tx.send(());
    server_for_shutdown.close_connections_for_shutdown();
    // Hard failure, not a warning. Upgraded WebSocket handlers are tracked
    // separately from `axum::serve`, so the serve join below can succeed
    // while handlers are still live — and a warning here would let the test
    // pass in exactly the leaky state this teardown exists to prevent.
    // `RunningTestServer::shutdown` asserts on this for the same reason.
    let remaining = server_for_shutdown
        .wait_for_shutdown_connections(settle)
        .await;
    anyhow::ensure!(
        remaining == 0,
        "test server retained {remaining} WebSocket handler(s) after shutdown"
    );
    // `&mut` matters: passing the handle by value would drop it on timeout,
    // and dropping a `JoinHandle` detaches the task rather than cancelling
    // it — leaving the serve task and any still-registered handlers alive,
    // which is the exact failure mode this teardown exists to prevent.
    let mut server_task = server_task;
    match tokio::time::timeout(settle, &mut server_task).await {
        Ok(joined) => {
            joined.context("test server task panicked")?;
        }
        Err(_) => {
            server_task.abort();
            let _ = server_task.await;
            anyhow::bail!("test server task did not stop after connection drain");
        }
    }
    exchange
}

/// One real upgraded WebSocket: the production sink type on the server
/// half, and the client half of the same TCP connection. Nothing here is
/// mocked — the teardown path under test writes real frames that the
/// client either observes or does not.
struct UpgradedSocketPair {
    server_sink: futures_util::stream::SplitSink<WebSocket, Message>,
    _server_stream: futures_util::stream::SplitStream<WebSocket>,
    client: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    serve_task: tokio::task::JoinHandle<()>,
}

impl UpgradedSocketPair {
    async fn connect() -> Self {
        Self::connect_with_small_client_recv_buffer(None).await
    }

    async fn connect_with_small_client_recv_buffer(clamped_recv_buffer: Option<u32>) -> Self {
        Self::connect_with_clamped_buffers(clamped_recv_buffer, None).await
    }

    async fn connect_with_clamped_buffers(
        clamped_recv_buffer: Option<u32>,
        clamped_listener_send_buffer: Option<u32>,
    ) -> Self {
        let (listener, addr) = match clamped_listener_send_buffer {
            Some(send_buffer_bytes) => {
                let socket = tokio::net::TcpSocket::new_v4()
                    .expect("create IPv4 TCP socket for upgraded-pair listener");
                socket
                    .set_send_buffer_size(send_buffer_bytes)
                    .expect("clamp listener SO_SNDBUF before upgraded-pair bind");
                socket
                    .bind(
                        "127.0.0.1:0"
                            .parse()
                            .expect("upgraded-pair listener address"),
                    )
                    .expect("bind upgraded-pair listener");
                let listener = socket.listen(1024).expect("listen upgraded-pair listener");
                let addr = listener.local_addr().expect("read upgraded-pair address");
                (listener, addr)
            }
            None => {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind upgraded-pair listener");
                let addr = listener.local_addr().expect("read upgraded-pair address");
                (listener, addr)
            }
        };
        let (socket_tx, socket_rx) = tokio::sync::oneshot::channel::<WebSocket>();
        let socket_tx = Arc::new(std::sync::Mutex::new(Some(socket_tx)));
        let app = axum::Router::new().route(
            "/ws",
            axum::routing::get(move |upgrade: axum::extract::WebSocketUpgrade| {
                let socket_tx = Arc::clone(&socket_tx);
                async move {
                    upgrade.on_upgrade(move |socket| async move {
                        let handoff = socket_tx
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .take()
                            .expect("upgraded-pair handoff is used once");
                        let _ = handoff.send(socket);
                    })
                }
            }),
        );
        let serve_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = match clamped_recv_buffer {
            Some(recv_buffer_bytes) => {
                let socket = tokio::net::TcpSocket::new_v4()
                    .expect("create IPv4 TCP socket for upgraded pair");
                socket
                    .set_recv_buffer_size(recv_buffer_bytes)
                    .expect("clamp SO_RCVBUF before upgraded-pair connect");
                let stream = socket.connect(addr).await.expect("upgraded-pair connect");
                let url = format!("ws://{addr}/ws");
                tokio_tungstenite::client_async(
                    url,
                    tokio_tungstenite::MaybeTlsStream::Plain(stream),
                )
                .await
                .expect("clamped upgraded-pair client upgrade")
                .0
            }
            None => {
                connect_async(format!("ws://{addr}/ws"))
                    .await
                    .expect("client upgrade")
                    .0
            }
        };
        let socket = socket_rx.await.expect("server socket handoff");
        let (server_sink, server_stream) = socket.split();
        Self {
            server_sink,
            _server_stream: server_stream,
            client,
            serve_task,
        }
    }

    /// Fill the real transport until a write stalls for 50 ms on the real
    /// clock. A first Pending poll can be transient socket readiness, and
    /// kernel buffering differs by OS. Bound setup to sixteen frames.
    async fn stall_server_sink(&mut self) -> usize {
        for frames in 1..=16 {
            match tokio::time::timeout(
                Duration::from_millis(50),
                self.server_sink
                    .send(Message::Binary(vec![0_u8; 8 << 20].into())),
            )
            .await
            {
                Err(_) => return frames,
                Ok(result) => result.expect("pressure frame write"),
            }
        }
        panic!("non-reading peer accepted 128 MiB without a stalled write");
    }

    /// Drain the client until the server's close frame arrives, returning
    /// the `n` values of every `GameData` frame that reached the wire.
    async fn drain_written_game_data(&mut self) -> Vec<u64> {
        let mut written = Vec::new();
        let drain = async {
            while let Some(frame) = self.client.next().await {
                match frame.expect("client frame") {
                    TungsteniteMessage::Text(text) => {
                        let message: ServerMessage = serde_json::from_str(&text)
                            .unwrap_or_else(|error| panic!("decode {text}: {error}"));
                        if let ServerMessage::GameData { data, .. } = message {
                            written.push(
                                data.get("n")
                                    .and_then(serde_json::Value::as_u64)
                                    .expect("ledger frame carries its n"),
                            );
                        }
                    }
                    TungsteniteMessage::Close(_) => return,
                    _other_frame => continue,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("server never closed the upgraded socket");
        written
    }

    async fn read_exact_close(&mut self) -> (u16, String) {
        match tokio::time::timeout(Duration::from_secs(10), self.client.next()).await {
            Ok(Some(Ok(TungsteniteMessage::Close(Some(frame))))) => {
                (frame.code.into(), frame.reason.to_string())
            }
            Ok(Some(Ok(frame))) => panic!("application frame leaked before close: {frame:?}"),
            Ok(Some(Err(error))) => panic!("transport error before close: {error}"),
            Ok(None) => panic!("socket ended without a close frame"),
            Err(_elapsed) => panic!("timed out waiting for close frame"),
        }
    }

    async fn shutdown(self) {
        self.serve_task.abort();
        let _ = self.serve_task.await;
    }
}

/// Server-side transport counters for the coalesced-write tests (#1928):
/// each socket write that moved bytes, and a switch that parks writes.
#[derive(Default)]
struct TransportWrites {
    writes: std::sync::atomic::AtomicUsize,
    parked: std::sync::atomic::AtomicBool,
}

struct CountingStream {
    socket: tokio::net::TcpStream,
    transport: Arc<TransportWrites>,
}

impl tokio::io::AsyncRead for CountingStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.socket).poll_read(cx, buffer)
    }
}

impl tokio::io::AsyncWrite for CountingStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        // A parked write never completes. The tests cancel it.
        if self.transport.parked.load(Ordering::Acquire) {
            return std::task::Poll::Pending;
        }
        let result = std::pin::Pin::new(&mut self.socket).poll_write(cx, bytes);
        if matches!(result, std::task::Poll::Ready(Ok(written)) if written > 0) {
            self.transport.writes.fetch_add(1, Ordering::AcqRel);
        }
        result
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

struct CountingListener {
    listener: tokio::net::TcpListener,
    transport: Arc<TransportWrites>,
}

impl axum::serve::Listener for CountingListener {
    type Io = CountingStream;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (socket, address) = self
            .listener
            .accept()
            .await
            .expect("accept counting socket");
        (
            CountingStream {
                socket,
                transport: Arc::clone(&self.transport),
            },
            address,
        )
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// An upgraded pair whose server transport counts its socket writes.
async fn counting_socket_pair() -> (UpgradedSocketPair, Arc<TransportWrites>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind counting listener");
    let addr = listener.local_addr().expect("read counting address");
    let transport = Arc::new(TransportWrites::default());
    let (socket_tx, socket_rx) = tokio::sync::oneshot::channel::<WebSocket>();
    let socket_tx = Arc::new(std::sync::Mutex::new(Some(socket_tx)));
    let app = axum::Router::new().route(
        "/ws",
        axum::routing::get(move |upgrade: axum::extract::WebSocketUpgrade| {
            let socket_tx = Arc::clone(&socket_tx);
            async move {
                upgrade.on_upgrade(move |socket| async move {
                    let handoff = socket_tx
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take()
                        .expect("counting handoff is used once");
                    let _ = handoff.send(socket);
                })
            }
        }),
    );
    let counting = CountingListener {
        listener,
        transport: Arc::clone(&transport),
    };
    let serve_task = tokio::spawn(async move {
        let _ = axum::serve(counting, app).await;
    });
    let client = connect_async(format!("ws://{addr}/ws"))
        .await
        .expect("client upgrade")
        .0;
    let socket = socket_rx.await.expect("server socket handoff");
    let (server_sink, server_stream) = socket.split();
    (
        UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            client,
            serve_task,
        },
        transport,
    )
}

impl UpgradedSocketPair {
    /// Read `count` application messages and the payload bytes the
    /// client saw.
    async fn read_messages(&mut self, count: usize) -> (Vec<ServerMessage>, usize) {
        let mut seen = Vec::with_capacity(count);
        let mut bytes = 0_usize;
        while seen.len() < count {
            let frame = tokio::time::timeout(Duration::from_secs(5), self.client.next())
                .await
                .unwrap_or_else(|_| panic!("message {} never arrived; saw {seen:?}", seen.len()))
                .expect("client stream ended")
                .expect("client frame");
            let TungsteniteMessage::Text(text) = frame else {
                panic!("unexpected frame {frame:?}");
            };
            bytes = bytes.saturating_add(text.len());
            seen.push(
                serde_json::from_str::<ServerMessage>(&text)
                    .unwrap_or_else(|error| panic!("decode {text}: {error}")),
            );
        }
        (seen, bytes)
    }

    /// Read `count` `GameData` frames. Returns each frame's `n` and the
    /// payload bytes the client saw.
    async fn read_game_data(&mut self, count: usize) -> (Vec<u64>, usize) {
        let (messages, bytes) = self.read_messages(count).await;
        (messages.iter().map(ledger_n).collect(), bytes)
    }
}

/// The `n` of a ledger `GameData` message.
fn ledger_n(message: &ServerMessage) -> u64 {
    match message {
        ServerMessage::GameData { data, .. } => data
            .get("n")
            .and_then(serde_json::Value::as_u64)
            .expect("ledger frame carries its n"),
        other => panic!("expected ledger data, got {other:?}"),
    }
}

/// Reliable ledger data whose JSON carries `pad` filler bytes.
fn padded_ledger_data(seq: u64, pad: usize) -> crate::coordination::outbound_queue::OutboundData {
    let from_player = PlayerId::from_u128(9);
    let class = crate::protocol::DeliveryClass::Reliable;
    crate::coordination::outbound_queue::OutboundData::new(
        Arc::new(ServerMessage::GameData {
            from_player,
            data: serde_json::json!({ "n": seq, "pad": "x".repeat(pad) }),
            seq: Some(seq),
            epoch: Some(1),
            class: Some(class),
            key: None,
            sender_index: None,
        }),
        crate::coordination::outbound_queue::DataDeliveryMetadata {
            class,
            key: None,
            from_player,
            room_id: crate::protocol::RoomId::from_u128(11),
            epoch: 1,
            seq,
        },
    )
}

/// One live coalesced write of `first`, with fresh close and probe state.
async fn coalesce_once(
    pair: &mut UpgradedSocketPair,
    batcher: &mut MessageBatcher,
    rx: &crate::coordination::outbound_queue::OutboundReceiver,
    first: crate::coordination::outbound_queue::QueuedOutbound,
    server: &Arc<EnhancedGameServer>,
) -> Result<(), QueueWriteError> {
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    crate::websocket::batching::send_coalesced(
        &mut pair.server_sink,
        batcher,
        rx,
        first,
        &PlayerId::from_u128(9),
        server,
        &close_signal,
        &probe_state,
        Duration::from_secs(10),
    )
    .await
}

/// #1928: data queued behind the selected item reaches the socket in one
/// transport write, in order. Each item counts as delivered once, and the
/// egress charge equals the payload bytes the client saw.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn coalesced_write_sends_queued_data_in_one_transport_write() {
    let server = test_server().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    for seq in 1..=8 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let first = rx.try_recv().expect("select seq 1");
    let (mut pair, transport) = counting_socket_pair().await;
    let mut batcher = MessageBatcher::new(1, 1);
    transport.writes.store(0, Ordering::Release);
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

    crate::websocket::batching::send_coalesced(
        &mut pair.server_sink,
        &mut batcher,
        &rx,
        first,
        &PlayerId::from_u128(9),
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(10),
    )
    .await
    .expect("coalesced write");
    let transport_writes = transport.writes.load(Ordering::Acquire);
    assert_eq!(
        probe_state.borrow().outbound_generation,
        1,
        "one flush records outbound activity once"
    );
    let (seen, client_bytes) = pair.read_game_data(8).await;

    assert_eq!(seen, (1..=8).collect::<Vec<_>>(), "queue order on the wire");
    assert_eq!(transport_writes, 1, "one flush, one transport write");
    let metrics = server.metrics();
    assert_eq!(metrics.delivery_metrics_by_class().reliable.delivered, 8);
    assert_eq!(
        metrics.websocket_egress_bytes_total.load(Ordering::Relaxed),
        u64::try_from(client_bytes).unwrap_or(u64::MAX)
    );
    assert!(!rx.abandoned_in_flight_write());
    assert_eq!((rx.len(), batcher.len()), (0, 0));
    pair.shutdown().await;
}

/// Queued control keeps its priority: it ends the batch before any data
/// behind it, and stays queued for the next selection.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn coalesced_write_stops_at_queued_control() {
    let server = test_server().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    for seq in 1..=3 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let first = rx.try_recv().expect("select seq 1");
    tx.try_enqueue_control(Arc::new(ServerMessage::Error {
        message: "control behind the selected data".to_string(),
        error_code: None,
    }))
    .expect("queue control");
    let mut pair = UpgradedSocketPair::connect().await;
    let mut batcher = MessageBatcher::new(1, 1);

    coalesce_once(&mut pair, &mut batcher, &rx, first, &server)
        .await
        .expect("coalesced write");

    assert_eq!(pair.read_game_data(1).await.0, vec![1]);
    assert_eq!(
        server
            .metrics()
            .delivery_metrics_by_class()
            .reliable
            .delivered,
        1
    );
    assert_eq!(batcher.len(), 0);
    let next = rx.try_recv().expect("control is still queued");
    assert!(next.is_control(), "control is next, ahead of seq 2");
    assert_eq!(rx.len(), 2, "seq 2 and 3 are still queued");

    // A selected control item takes the single-item path: data behind it
    // does not join its write.
    coalesce_once(&mut pair, &mut batcher, &rx, next, &server)
        .await
        .expect("control write");
    let (messages, _) = pair.read_messages(1).await;
    assert!(
        matches!(&messages[0], ServerMessage::Error { .. }),
        "{messages:?}"
    );
    assert_eq!(rx.len(), 2, "seq 2 and 3 are still queued after control");
    assert_eq!(
        server
            .metrics()
            .delivery_metrics_by_class()
            .reliable
            .delivered,
        1
    );
    pair.shutdown().await;
}

/// A coalesced flush that passes the batch's sojourn deadline requests a
/// slow-consumer close, fences the queue, and abandons the batch.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn expired_coalesced_flush_closes_as_slow_consumer() {
    let server = test_server().await;
    let (mut pair, transport) = counting_socket_pair().await;
    transport.parked.store(true, Ordering::Release);
    // Socket setup ran on the real clock. From here the clock moves only
    // when the runtime is idle, so the 50 ms deadline starts at the enqueue
    // and fires only after the writer parked with every item in its batch.
    tokio::time::pause();
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    tx.try_enqueue_data(ledger_data(1)).expect("queue seq 1");
    for seq in 2..=3 {
        tx.try_enqueue_data(class_ledger_data(
            seq,
            crate::protocol::DeliveryClass::Volatile,
            None,
        ))
        .unwrap_or_else(|_| panic!("queue volatile seq {seq}"));
    }
    // Seq 1 has waited 20 ms of its 50 ms sojourn: enough budget left to
    // form a batch. Its queue-age deadline, not a fresh write-progress
    // deadline, bounds the batch.
    tokio::time::advance(Duration::from_millis(20)).await;
    let first = rx.try_recv().expect("select seq 1");
    let mut batcher = MessageBatcher::new(1, 1);
    let (close_signal, close_listener) = ConnectionCloseSignal::channel();
    let write_started_at = Instant::now();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        crate::websocket::batching::send_coalesced(
            &mut pair.server_sink,
            &mut batcher,
            &rx,
            first,
            &PlayerId::from_u128(9),
            &server,
            &close_signal,
            &probe_state,
            Duration::from_millis(50),
        ),
    )
    .await
    .expect("the sojourn deadline ends the parked flush");
    let expired_after = write_started_at.elapsed();
    tokio::time::resume();

    assert_eq!(result, Err(QueueWriteError::SojournExpired));
    assert!(
        expired_after < Duration::from_millis(50),
        "seq 1's queue age sets the deadline: expired after {expired_after:?}"
    );
    assert_eq!(
        close_listener.requested_reason(),
        Some(CloseReason::SlowConsumer)
    );
    assert!(rx.abandoned_in_flight_write());
    let by_class = server.metrics().delivery_metrics_by_class();
    assert_eq!(
        (
            by_class.reliable.delivered,
            by_class.reliable.abandoned,
            by_class.volatile.abandoned
        ),
        (0, 1, 2)
    );
    assert_eq!((rx.len(), batcher.len()), (0, 0));
    pair.shutdown().await;
}

/// An item that cannot join the batch waits in the batcher, ahead of the
/// rest of the queue, and the frames before it are written. The cases: an
/// item over the outbound size limit, which then takes today's
/// rejected-before-write path, and an item past the byte budget.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn coalesced_write_stages_an_item_that_cannot_join() {
    use crate::websocket::batching::MAX_COALESCED_BYTES;

    let over_limit = ServerConfig::default().max_outbound_message_size;
    let third = MAX_COALESCED_BYTES / 3;
    for (context, pads, written, too_large) in [
        ("over the size limit", [0, over_limit, 0], vec![1], true),
        (
            "past the byte budget",
            [third, third, third],
            vec![1, 2],
            false,
        ),
    ] {
        let server = test_server().await;
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for (seq, pad) in (1..).zip(pads.into_iter().chain([0])) {
            tx.try_enqueue_data(padded_ledger_data(seq, pad))
                .unwrap_or_else(|_| panic!("{context}: queue seq {seq}"));
        }
        let first = rx.try_recv().expect("select seq 1");
        let mut pair = UpgradedSocketPair::connect().await;
        let mut batcher = MessageBatcher::new(1, 1);

        coalesce_once(&mut pair, &mut batcher, &rx, first, &server)
            .await
            .unwrap_or_else(|error| panic!("{context}: coalesced write {error:?}"));

        assert_eq!(
            pair.read_game_data(written.len()).await.0,
            written,
            "{context}"
        );
        let staged_seq = u64::try_from(written.len()).unwrap_or(u64::MAX) + 1;
        assert_eq!(
            batcher.len(),
            1,
            "{context}: the next item waits in the batcher"
        );
        assert_eq!(
            rx.len(),
            4 - written.len() - 1,
            "{context}: the rest stays queued"
        );
        assert!(
            !rx.abandoned_in_flight_write(),
            "{context}: nothing was fenced"
        );
        assert_eq!(
            server
                .metrics()
                .delivery_metrics_by_class()
                .reliable
                .delivered,
            u64::try_from(written.len()).unwrap_or(u64::MAX),
            "{context}"
        );
        let staged = batcher.pop_front().expect("staged item");
        assert_eq!(
            staged.metadata.expect("stamped").seq,
            staged_seq,
            "{context}"
        );
        let next_queued = rx.try_recv().expect("the rest stays queued");
        assert_eq!(
            next_queued.metadata.expect("stamped").seq,
            staged_seq + 1,
            "{context}: the staged item is next in queue order"
        );
        if too_large {
            let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
            let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
            let rejected = send_queued(
                &mut pair.server_sink,
                staged,
                None,
                &rx,
                &PlayerId::from_u128(9),
                &server,
                &close_signal,
                &probe_state,
                Duration::from_secs(10),
                WritePhase::Live,
            )
            .await;
            assert_eq!(rejected, Err(QueueWriteError::OutboundMessageTooLarge));
            assert!(
                !rx.abandoned_in_flight_write(),
                "{context}: a rejected item does not fence"
            );
            assert_eq!(
                server
                    .metrics()
                    .delivery_metrics_by_class()
                    .reliable
                    .abandoned,
                1
            );
        }
        pair.shutdown().await;
    }
}

/// A pending unsupported-format report goes before the next data frame.
/// The coalesced writer leaves that write to the single-item path, which
/// writes the report first. Then coalescing resumes.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn coalesced_write_lets_a_pending_report_go_first() {
    let server = test_server().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    let from_player = PlayerId::from_u128(9);
    let undeliverable = |seq: u64| {
        crate::coordination::outbound_queue::OutboundData::new(
            Arc::new(ServerMessage::GameDataBinary {
                from_player,
                encoding: crate::protocol::GameDataEncoding::MessagePack,
                payload: bytes::Bytes::from_static(&[0xc1]),
                seq: Some(seq),
                epoch: Some(1),
                class: None,
                key: None,
                sender_index: None,
                codec: None,
            }),
            crate::coordination::outbound_queue::DataDeliveryMetadata {
                class: crate::protocol::DeliveryClass::Reliable,
                key: None,
                from_player,
                room_id: crate::protocol::RoomId::from_u128(11),
                epoch: 1,
                seq,
            },
        )
    };
    tx.try_enqueue_data(ledger_data(1)).expect("queue seq 1");
    for seq in 2..=3 {
        tx.try_enqueue_data(undeliverable(seq))
            .unwrap_or_else(|_| panic!("queue undeliverable seq {seq}"));
    }
    for seq in 4..=5 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let mut pair = UpgradedSocketPair::connect().await;
    let mut batcher = MessageBatcher::new(1, 1);
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

    let first = rx.try_recv().expect("select seq 1");
    coalesce_once(&mut pair, &mut batcher, &rx, first, &server)
        .await
        .expect("seq 1 alone: seq 2 cannot join");
    // The first omission writes its report with the sender's notice. The
    // notice is rate limited, so the second omission's report waits. The
    // paused clock keeps both omissions inside one notice interval. A
    // running blocking task stops the current-thread runtime from
    // auto-advancing that clock, even if a socket write waits.
    let (release_clock, hold_clock) = std::sync::mpsc::channel::<()>();
    let clock_hold = tokio::task::spawn_blocking(move || {
        let _released = hold_clock.recv();
    });
    tokio::time::pause();
    for seq in 2..=3 {
        let selected = rx.try_recv().expect("select an undeliverable item");
        assert!(!selected.is_coalescible(rx.game_data_format()));
        send_queued(
            &mut pair.server_sink,
            selected,
            None,
            &rx,
            &PlayerId::from_u128(9),
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(10),
            WritePhase::Live,
        )
        .await
        .unwrap_or_else(|error| panic!("seq {seq} is counted: {error:?}"));
    }
    assert!(rx.has_pending_unsupported_report(), "seq 3's report waits");
    tokio::time::resume();
    release_clock.send(()).expect("release the clock hold");
    clock_hold.await.expect("clock hold task");
    for seq in 4..=5 {
        let selected = rx.try_recv().expect("select ledger data");
        coalesce_once(&mut pair, &mut batcher, &rx, selected, &server)
            .await
            .unwrap_or_else(|error| panic!("seq {seq}: {error:?}"));
        assert!(!rx.has_pending_unsupported_report(), "seq {seq}");
    }

    let (messages, _) = pair.read_messages(6).await;
    let labels: Vec<String> = messages
        .iter()
        .map(|message| match message {
            ServerMessage::GameData { .. } => format!("data {}", ledger_n(message)),
            ServerMessage::DeliveryReport(report) => {
                format!("report {}", report.per_class.reliable.unsupported_format)
            }
            ServerMessage::Error { .. } => "notice".to_string(),
            other => panic!("unexpected message {other:?}"),
        })
        .collect();
    assert_eq!(
        labels,
        ["data 1", "report 1", "notice", "report 2", "data 4", "data 5"]
    );
    assert_eq!(
        server
            .metrics()
            .delivery_metrics_by_class()
            .reliable
            .delivered,
        3
    );
    assert_eq!((rx.len(), batcher.len()), (0, 0));
    pair.shutdown().await;
}

/// After a report write whose wire position is unknown, the single-item
/// path refuses to write data. The coalesced writer must refuse too.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn coalesced_write_refuses_data_after_an_ambiguous_report_write() {
    let server = test_server().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    for seq in 1..=2 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let first = rx.try_recv().expect("select seq 1");
    drop(rx.begin_report_write());
    assert!(rx.report_write_is_ambiguous());
    let mut pair = UpgradedSocketPair::connect().await;
    let mut batcher = MessageBatcher::new(1, 1);

    let result = coalesce_once(&mut pair, &mut batcher, &rx, first, &server).await;

    assert_eq!(result, Err(QueueWriteError::SocketClosed));
    assert_eq!(
        server
            .metrics()
            .delivery_metrics_by_class()
            .reliable
            .delivered,
        0
    );
    assert_eq!((rx.len(), batcher.len()), (1, 0), "seq 2 stays queued");
    pair.shutdown().await;
}

/// An item already staged in the batcher goes before anything still
/// queued, so the selected item takes the single-item path and no queued
/// item joins its write.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn coalesced_write_lets_a_staged_item_go_first() {
    let server = test_server().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    for seq in 1..=3 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let first = rx.try_recv().expect("select seq 1");
    let mut batcher = MessageBatcher::new(1, 1);
    let staged = rx.try_recv().expect("stage seq 2");
    batcher.queue(staged);
    let mut pair = UpgradedSocketPair::connect().await;

    coalesce_once(&mut pair, &mut batcher, &rx, first, &server)
        .await
        .expect("seq 1 alone");

    assert_eq!(pair.read_game_data(1).await.0, vec![1]);
    assert_eq!(
        (batcher.len(), rx.len()),
        (1, 1),
        "seq 2 staged, seq 3 queued"
    );
    pair.shutdown().await;
}

/// One live writer-loop write of `selected`, as the send task makes it.
async fn live_select_once(
    pair: &mut UpgradedSocketPair,
    batcher: &mut MessageBatcher,
    rx: &mut crate::coordination::outbound_queue::OutboundReceiver,
    selected: crate::coordination::outbound_queue::QueuedOutbound,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
) -> Result<(), QueueWriteError> {
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let lifecycle = ClientLifecycle::for_test(PlayerId::from_u128(9));
    write_live_selection(
        &mut pair.server_sink,
        batcher,
        rx,
        selected,
        &lifecycle,
        server,
        close_signal,
        &probe_state,
        Duration::from_secs(10),
    )
    .await
}

/// #1928: with batching off, the live writer sends the data queued
/// behind a selected item with one flush, so one transport write carries
/// every frame.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn live_selection_coalesces_queued_data_when_batching_is_off() {
    let server = test_server().await;
    assert!(!server.config().websocket_config.enable_batching);
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    for seq in 1..=8 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let selected = rx.try_recv().expect("select seq 1");
    let (mut pair, transport) = counting_socket_pair().await;
    let mut batcher = MessageBatcher::new(1, 1);
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    transport.writes.store(0, Ordering::Release);

    live_select_once(
        &mut pair,
        &mut batcher,
        &mut rx,
        selected,
        &server,
        &close_signal,
    )
    .await
    .expect("live write");
    let transport_writes = transport.writes.load(Ordering::Acquire);

    assert_eq!(pair.read_game_data(8).await.0, (1..=8).collect::<Vec<_>>());
    assert_eq!(transport_writes, 1, "one flush for the queued data");
    let flushes = server
        .metrics()
        .snapshot()
        .await
        .connections
        .websocket_flush_frames;
    assert_eq!(
        (flushes.count, flushes.frames),
        (1, 8),
        "one live write that flushed 8 frames"
    );
    assert_eq!(
        server
            .metrics()
            .delivery_metrics_by_class()
            .reliable
            .delivered,
        8
    );
    assert_eq!((rx.len(), batcher.len()), (0, 0));
    pair.shutdown().await;
}

/// #2009: on a connection that coalesced recently, a fan-out that
/// becomes runnable together with the writer joins the writer's flush.
/// On this current-thread runtime, the spawned task runs only when the
/// writer yields. A first 2-frame write (seq 1-2) sets the connection's
/// credit. The writer then yields once after it stages seq 3, so the task
/// queues seq 4-6 before the drain, and one flush carries all four.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn live_selection_lets_a_runnable_fan_out_join_the_flush() {
    let server = test_server().await;
    assert!(!server.config().websocket_config.enable_batching);
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    let (mut pair, transport) = counting_socket_pair().await;
    let mut batcher = MessageBatcher::new(1, 1);
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    for seq in 1..=2 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let selected = rx.try_recv().expect("select seq 1");
    live_select_once(
        &mut pair,
        &mut batcher,
        &mut rx,
        selected,
        &server,
        &close_signal,
    )
    .await
    .expect("first live write");
    assert!(
        batcher.yields_before_drain(),
        "a 2-frame write sets the credit"
    );

    tx.try_enqueue_data(ledger_data(3)).expect("queue seq 3");
    let selected = rx.try_recv().expect("select seq 3");
    let fan_out = tokio::spawn(async move {
        for seq in 4..=6 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        tx
    });
    transport.writes.store(0, Ordering::Release);
    live_select_once(
        &mut pair,
        &mut batcher,
        &mut rx,
        selected,
        &server,
        &close_signal,
    )
    .await
    .expect("second live write");
    let transport_writes = transport.writes.load(Ordering::Acquire);
    let _tx = fan_out.await.expect("fan-out task");

    let flushes = server
        .metrics()
        .snapshot()
        .await
        .connections
        .websocket_flush_frames;
    assert_eq!(
        (flushes.count, flushes.frames),
        (2, 6),
        "two live writes: seq 1-2, then seq 3 with the fan-out's 3 frames"
    );
    assert_eq!(transport_writes, 1, "one flush for seq 3 and the fan-out");
    assert_eq!(pair.read_game_data(6).await.0, vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(
        server
            .metrics()
            .delivery_metrics_by_class()
            .reliable
            .delivered,
        6
    );
    assert_eq!((rx.len(), batcher.len()), (0, 0));
    pair.shutdown().await;
}

/// #2009: a connection that has not coalesced recently skips the yield,
/// because it cannot gain a frame (a recipient with one sender). On a
/// fresh connection the writer flushes seq 1 alone, and the fan-out's
/// frames stay queued for the next write.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn live_selection_skips_the_yield_without_recent_coalescing() {
    let server = test_server().await;
    assert!(!server.config().websocket_config.enable_batching);
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    tx.try_enqueue_data(ledger_data(1)).expect("queue seq 1");
    let selected = rx.try_recv().expect("select seq 1");
    let (mut pair, transport) = counting_socket_pair().await;
    let mut batcher = MessageBatcher::new(1, 1);
    assert!(
        !batcher.yields_before_drain(),
        "a fresh connection has no credit"
    );
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let fan_out = tokio::spawn(async move {
        for seq in 2..=4 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        tx
    });
    transport.writes.store(0, Ordering::Release);

    live_select_once(
        &mut pair,
        &mut batcher,
        &mut rx,
        selected,
        &server,
        &close_signal,
    )
    .await
    .expect("live write");
    let transport_writes = transport.writes.load(Ordering::Acquire);
    let _tx = fan_out.await.expect("fan-out task");

    let flushes = server
        .metrics()
        .snapshot()
        .await
        .connections
        .websocket_flush_frames;
    assert_eq!(
        (flushes.count, flushes.frames),
        (1, 1),
        "no yield: seq 1 flushes alone"
    );
    assert_eq!(transport_writes, 1);
    assert_eq!(pair.read_game_data(1).await.0, vec![1]);
    assert!(
        !batcher.yields_before_drain(),
        "a 1-frame write sets no credit"
    );
    assert_eq!(
        (rx.len(), batcher.len()),
        (3, 0),
        "seq 2-4 wait in the queue"
    );
    pair.shutdown().await;
}

/// Control keeps its priority over coalesced data: queued data, data,
/// control reaches the wire as control, data, data in at most 2 writes.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn live_selection_writes_control_first_then_coalesced_data() {
    let server = test_server().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    for seq in 1..=2 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    tx.try_enqueue_control(Arc::new(ServerMessage::Error {
        message: "control queued after data".to_string(),
        error_code: None,
    }))
    .expect("queue control");
    let (mut pair, transport) = counting_socket_pair().await;
    let mut batcher = MessageBatcher::new(1, 1);
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    transport.writes.store(0, Ordering::Release);

    while !rx.is_empty() {
        let selected = rx
            .recv()
            .await
            .expect("receive succeeds")
            .expect("an item is ready");
        live_select_once(
            &mut pair,
            &mut batcher,
            &mut rx,
            selected,
            &server,
            &close_signal,
        )
        .await
        .expect("live write");
    }
    let transport_writes = transport.writes.load(Ordering::Acquire);

    let (messages, _) = pair.read_messages(3).await;
    assert!(
        matches!(&messages[0], ServerMessage::Error { .. }),
        "control goes first: {messages:?}"
    );
    assert_eq!(
        messages[1..].iter().map(ledger_n).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(
        transport_writes <= 2,
        "control, then one coalesced write: {transport_writes} writes"
    );
    pair.shutdown().await;
}

/// With timer batching on, the live writer keeps one write per item.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn live_selection_does_not_coalesce_when_batching_is_on() {
    let mut config = ServerConfig::default();
    config.websocket_config.enable_batching = true;
    let server = test_server_with_config(config).await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    for seq in 1..=3 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let selected = rx.try_recv().expect("select seq 1");
    let mut pair = UpgradedSocketPair::connect().await;
    let mut batcher = MessageBatcher::new(1, 1);
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();

    live_select_once(
        &mut pair,
        &mut batcher,
        &mut rx,
        selected,
        &server,
        &close_signal,
    )
    .await
    .expect("live write");

    assert_eq!(pair.read_game_data(1).await.0, vec![1]);
    assert_eq!(rx.len(), 2, "seq 2 and 3 stay queued");
    let flushes = server
        .metrics()
        .snapshot()
        .await
        .connections
        .websocket_flush_frames;
    assert_eq!(
        (flushes.count, flushes.frames),
        (1, 1),
        "timer batching flushes each frame on its own"
    );
    pair.shutdown().await;
}

/// The close flush keeps one write per item, even with batching off.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn close_flush_batch_does_not_coalesce() {
    let server = test_server().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    tx.set_protocol_version(3);
    for seq in 1..=3 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let mut batcher = MessageBatcher::new(1, 1);
    let staged = rx.try_recv().expect("stage seq 1");
    batcher.queue(staged);
    let mut pair = UpgradedSocketPair::connect().await;
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

    send_batch(
        &mut pair.server_sink,
        &mut batcher,
        &mut rx,
        &PlayerId::from_u128(9),
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(10),
        WritePhase::CloseFlush,
    )
    .await
    .expect("close-flush write");

    assert_eq!(pair.read_game_data(1).await.0, vec![1]);
    assert_eq!(rx.len(), 2, "the close flush writes the rest one by one");
    assert_eq!(
        server
            .metrics()
            .snapshot()
            .await
            .connections
            .websocket_flush_frames
            .count,
        0,
        "a close flush is not a live write"
    );
    pair.shutdown().await;
}

/// #1928 step 5: a traced connection coalesces too. The recorder traces
/// the batch as `WriterStart`, one `WriterFeed` per joined item, and one
/// `WriterDrain` per item in FIFO order, and the teardown after it as
/// `LifecycleClose`, `QueueClose` and `CloseFinish`. The captured JSONL is
/// the checked-in fixture that `scripts/run-delivery-trace-fixtures.sh`
/// replays through TLC.
#[cfg(feature = "trace-validation")]
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn live_selection_coalesces_and_traces_a_traced_connection() {
    let server = test_server().await;
    // Connect first: the batch must form well inside the sojourn budget.
    let mut pair = UpgradedSocketPair::connect().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
    let trace = Arc::new(
        crate::trace_validation::DeliveryTraceRecorder::new("recorder-coalesced-capture", 16)
            .expect("valid trace recorder"),
    );
    let (close_signal, _close_listener) =
        ConnectionCloseSignal::channel_with_trace(Arc::clone(&trace));
    // Protocol v2 data: the projection traces the reliable FIFO.
    let handle =
        crate::coordination::ClientDeliveryHandle::classified(tx.clone(), close_signal.clone());
    for seq in 1..=3_u64 {
        let message = Arc::new(ServerMessage::GameData {
            from_player: PlayerId::from_u128(9),
            data: serde_json::json!({ "n": seq }),
            seq: None,
            epoch: None,
            class: None,
            key: None,
            sender_index: None,
        });
        assert_eq!(
            crate::coordination::deliver_or_disconnect(
                &server.metrics(),
                Duration::from_secs(1),
                &PlayerId::from_u128(7),
                &handle,
                message,
            )
            .await,
            crate::coordination::DeliveryOutcome::Delivered,
            "deliver seq {seq}"
        );
    }
    let selected = rx.try_recv().expect("select seq 1");
    let mut batcher = MessageBatcher::new(1, 1);

    live_select_once(
        &mut pair,
        &mut batcher,
        &mut rx,
        selected,
        &server,
        &close_signal,
    )
    .await
    .expect("live write");
    assert_eq!(rx.len(), 0, "seq 2 and 3 joined the write");

    close_signal.request_close(CloseReason::Unregistered);
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    finalize_closed_connection(
        &mut pair.server_sink,
        &mut rx,
        &mut batcher,
        Some(CloseReason::Unregistered),
        &PlayerId::from_u128(9),
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(5),
    )
    .await;

    let mut captured = Vec::new();
    trace
        .write_jsonl_to(&mut captured)
        .expect("serialize captured trace");
    // Read at run time: the published package has no formal/ directory,
    // and its lib tests still compile with every feature.
    let fixture = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/formal/traces/recorder-coalesced-capture.jsonl"
    ))
    .expect("read the replayed fixture");
    assert_eq!(
        String::from_utf8(captured).expect("trace JSONL is UTF-8"),
        fixture,
        "the recorder's coalesced-write trace drifted from the replayed fixture"
    );
    assert_eq!(pair.read_game_data(3).await.0, vec![1, 2, 3]);
}

/// A batch shares its first item's deadline. With less than half of the
/// sojourn budget left, the item goes alone, so the fresh items behind it
/// keep their own deadlines. With more left, the batch forms.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn coalesced_write_sends_a_nearly_expired_item_alone() {
    for (age, written, queued) in [
        (Duration::from_secs(6), vec![1], 2),
        (Duration::from_secs(4), vec![1, 2, 3], 0),
    ] {
        let server = test_server().await;
        let mut pair = UpgradedSocketPair::connect().await;
        // A running blocking task stops the paused clock from
        // auto-advancing while a socket write waits.
        let (release_clock, hold_clock) = std::sync::mpsc::channel::<()>();
        let clock_hold = tokio::task::spawn_blocking(move || {
            let _released = hold_clock.recv();
        });
        tokio::time::pause();
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(16, 4, server.metrics());
        tx.set_protocol_version(3);
        for seq in 1..=3 {
            tx.try_enqueue_data(ledger_data(seq))
                .unwrap_or_else(|_| panic!("queue seq {seq}"));
        }
        tokio::time::advance(age).await;
        let first = rx.try_recv().expect("select seq 1");
        let mut batcher = MessageBatcher::new(1, 1);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

        crate::websocket::batching::send_coalesced(
            &mut pair.server_sink,
            &mut batcher,
            &rx,
            first,
            &PlayerId::from_u128(9),
            &server,
            &close_signal,
            &probe_state,
            Duration::from_secs(10),
        )
        .await
        .unwrap_or_else(|error| panic!("age {age:?}: {error:?}"));
        tokio::time::resume();
        release_clock.send(()).expect("release the clock hold");
        clock_hold.await.expect("clock hold task");

        assert_eq!(
            pair.read_game_data(written.len()).await.0,
            written,
            "age {age:?}"
        );
        assert_eq!(rx.len(), queued, "age {age:?}");
        pair.shutdown().await;
    }
}

/// A coalesced flush that is cancelled fences the queue and counts every
/// item it owned as abandoned. Items it did not pop stay queued, so
/// written + abandoned + queued = enqueued.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn cancelled_coalesced_flush_fences_and_abandons_the_batch() {
    use crate::websocket::sending::MAX_COALESCED_FRAMES;

    let server = test_server().await;
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(32, 4, server.metrics());
    tx.set_protocol_version(3);
    let enqueued = MAX_COALESCED_FRAMES + 2;
    for seq in 1..=u64::try_from(enqueued).unwrap_or(u64::MAX) {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    let first = rx.try_recv().expect("select seq 1");
    let (mut pair, transport) = counting_socket_pair().await;
    let mut batcher = MessageBatcher::new(1, 1);
    transport.parked.store(true, Ordering::Release);

    let cancelled = tokio::time::timeout(
        Duration::from_millis(200),
        coalesce_once(&mut pair, &mut batcher, &rx, first, &server),
    )
    .await;
    assert!(cancelled.is_err(), "the parked flush must not finish");

    let metrics = server.metrics();
    let by_class = metrics.delivery_metrics_by_class();
    assert!(
        rx.abandoned_in_flight_write(),
        "a cancelled batch fences the queue"
    );
    assert_eq!(by_class.reliable.delivered, 0);
    assert_eq!(
        by_class.reliable.abandoned,
        u64::try_from(MAX_COALESCED_FRAMES).unwrap_or(u64::MAX)
    );
    assert_eq!(
        metrics.websocket_messages_dropped.load(Ordering::Relaxed),
        u64::try_from(MAX_COALESCED_FRAMES).unwrap_or(u64::MAX)
    );
    assert_eq!((rx.len(), batcher.len()), (2, 0));
    assert_eq!(
        by_class.reliable.delivered + by_class.reliable.abandoned + 2,
        u64::try_from(enqueued).unwrap_or(u64::MAX)
    );

    // Teardown after the fence writes nothing that was still queued. The
    // close write can still flush frames the batch fed, so the client sees
    // a gap-free prefix of the batch, never seq 17 or 18.
    transport.parked.store(false, Ordering::Release);
    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    finalize_closed_connection(
        &mut pair.server_sink,
        &mut rx,
        &mut batcher,
        Some(CloseReason::Unregistered),
        &PlayerId::from_u128(9),
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(5),
    )
    .await;
    let written = pair.drain_written_game_data().await;
    let prefix_len = u64::try_from(written.len()).unwrap_or(u64::MAX);
    assert_eq!(
        written,
        (1..=prefix_len).collect::<Vec<_>>(),
        "a gap-free prefix"
    );
    assert!(
        written.len() <= MAX_COALESCED_FRAMES,
        "nothing queued behind the fence: {written:?}"
    );
    pair.shutdown().await;
}

// Regression #835: caller cancellation must retain the live socket tracker.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn canceled_socket_caller_preserves_tracking_until_connection_closes() {
    let server = test_server().await;
    let UpgradedSocketPair {
        server_sink,
        _server_stream: server_stream,
        mut client,
        serve_task,
    } = UpgradedSocketPair::connect().await;
    let socket = server_sink.reunite(server_stream).expect("reunite socket");
    let handler = tokio::spawn(handle_socket(
        socket,
        server.track_socket_task(),
        "127.0.0.1:45555".parse().unwrap(),
        None,
        2,
        "handler-cancellation-audit".to_string(),
    ));
    client
        .send(TungsteniteMessage::Text(
            serde_json::to_string(&ClientMessage::JoinRoom {
                game_name: "handler-cancellation-audit".to_string(),
                room_code: None,
                player_name: "player".to_string(),
                max_players: Some(2),
                supports_authority: Some(true),
                relay_transport: None,
                password: None,
                join_only: None,
            })
            .unwrap()
            .into(),
        ))
        .await
        .expect("send join");
    let player_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = client
                .next()
                .await
                .expect("join stream")
                .expect("join frame");
            if let TungsteniteMessage::Text(text) = frame {
                if let ServerMessage::RoomJoined(joined) = serde_json::from_str(&text).unwrap() {
                    break joined.player_id;
                }
            }
        }
    })
    .await
    .expect("join deadline");
    assert!(server.has_active_socket_tasks());
    handler.abort();
    assert!(handler.await.unwrap_err().is_cancelled());
    let tracked_after_abort = server.has_active_socket_tasks();
    let registered_after_abort = server.client_lifecycle(&player_id).is_some();
    client
        .send(TungsteniteMessage::Text(
            serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
        ))
        .await
        .expect("send post-cancellation ping");
    let post_abort_pong = tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(frame) = client.next().await {
            match frame.expect("post-cancellation frame") {
                TungsteniteMessage::Text(text) => {
                    if matches!(
                        serde_json::from_str::<ServerMessage>(&text).unwrap(),
                        ServerMessage::Pong
                    ) {
                        return true;
                    }
                }
                TungsteniteMessage::Close(_) => return false,
                _ => {}
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    client.close(None).await.expect("client close");
    let remaining = server
        .wait_for_shutdown_connections(Duration::from_secs(5))
        .await;
    let registered_after_close = server.client_lifecycle(&player_id).is_some();
    serve_task.abort();
    let _ = serve_task.await;
    assert!(
        tracked_after_abort,
        "live socket must retain its lifetime tracker after caller cancellation"
    );
    assert!(
        registered_after_abort,
        "caller cancellation must preserve the owned socket"
    );
    assert!(
        post_abort_pong,
        "owned socket must continue processing frames"
    );
    assert_eq!(
        remaining, 0,
        "client close must finish the owned supervisor"
    );
    assert!(
        !registered_after_close,
        "client close must remove the connection"
    );
}

/// Room cleanup after a disconnect can wait behind every other closing
/// connection. The socket must not wait with it: its TLS and WebSocket
/// buffers made a mass disconnect raise the server's memory peak (#2019).
#[cfg(signal_fish_repository_tests)]
#[tokio::test]
async fn closed_socket_is_released_before_room_cleanup_finishes() {
    use tokio::io::AsyncReadExt;

    let server = test_server().await;
    let gate = server.install_reconnect_teardown_test_gate();
    let UpgradedSocketPair {
        server_sink,
        _server_stream: server_stream,
        mut client,
        serve_task,
    } = UpgradedSocketPair::connect().await;
    let handler = tokio::spawn(handle_socket(
        server_sink.reunite(server_stream).expect("reunite socket"),
        server.track_socket_task(),
        "127.0.0.1:45562".parse().unwrap(),
        None,
        3,
        "socket-release-before-cleanup".to_string(),
    ));
    let joined = join_socket_audit_room(&mut client, "socket-release", None).await;
    client
        .send(TungsteniteMessage::Close(None))
        .await
        .expect("client close");
    tokio::time::timeout(Duration::from_secs(5), gate.wait_until_armed())
        .await
        .expect("unregister reaches the reconnect registration pause");

    // Cleanup is held at the pause. The server has already dropped its
    // socket, so the client's TCP stream reaches its end.
    let tokio_tungstenite::MaybeTlsStream::Plain(tcp) = client.get_mut() else {
        panic!("plain test transport");
    };
    let mut buffer = [0_u8; 256];
    let released = tokio::time::timeout(Duration::from_secs(5), async {
        while matches!(tcp.read(&mut buffer).await, Ok(read) if read > 0) {}
    })
    .await;
    let still_registered = server.client_lifecycle(&joined.player_id).is_some();
    gate.release();
    tokio::time::timeout(Duration::from_secs(5), handler)
        .await
        .expect("cleanup finishes after the pause")
        .expect("handler succeeds");
    serve_task.abort();
    let _ = serve_task.await;
    assert!(
        released.is_ok(),
        "the server kept its socket open while room cleanup waited"
    );
    assert!(
        still_registered,
        "the socket was released while cleanup was still held"
    );
    assert!(!server.has_active_socket_tasks());
}

async fn join_socket_audit_room(
    client: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    game_name: &str,
    room_code: Option<String>,
) -> crate::protocol::RoomJoinedPayload {
    client
        .send(TungsteniteMessage::Text(
            serde_json::to_string(&ClientMessage::JoinRoom {
                game_name: game_name.to_string(),
                room_code,
                player_name: "player".to_string(),
                max_players: Some(2),
                supports_authority: Some(true),
                relay_transport: None,
                password: None,
                join_only: None,
            })
            .unwrap()
            .into(),
        ))
        .await
        .expect("audit join");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = client
                .next()
                .await
                .expect("join stream")
                .expect("join frame");
            if let TungsteniteMessage::Text(text) = frame {
                if let ServerMessage::RoomJoined(joined) = serde_json::from_str(&text).unwrap() {
                    break *joined;
                }
            }
        }
    })
    .await
    .expect("audit join deadline")
}

#[tokio::test]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn shutdown_close_preserves_semantic_frame_with_unread_peer_data() {
    let server = test_server().await;
    let UpgradedSocketPair {
        server_sink,
        _server_stream: server_stream,
        mut client,
        serve_task,
    } = UpgradedSocketPair::connect_with_clamped_buffers(Some(8192), Some(32 * 1024)).await;
    // The clamped server send buffer keeps the queued 128 KiB tail from
    // fitting on any platform, so the writer blocks before the close.
    let mut handler = tokio::spawn(handle_socket(
        server_sink.reunite(server_stream).expect("reunite socket"),
        server.track_socket_task(),
        "127.0.0.1:45568".parse().unwrap(),
        None,
        3,
        "shutdown-unread-peer-data".to_string(),
    ));
    let joined = join_socket_audit_room(&mut client, "shutdown-unread-peer-data", None).await;
    let pause = arm_receive_ownership_pause(joined.player_id);
    client
        .send(TungsteniteMessage::Text(
            serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
        ))
        .await
        .expect("select held inbound frame");
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .expect("reader holds selected frame");
    for _ in 0..4 {
        server
            .send_error_to_player(&joined.player_id, "x".repeat(32 * 1024), None)
            .await
            .expect("queue outbound tail");
    }
    for _ in 0..64 {
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
            ))
            .await
            .expect("retain unread inbound frames");
    }
    server.begin_shutdown_drain();
    assert_eq!(server.close_connections_for_shutdown(), 1);
    // The client cannot read before shutdown without draining the tail. Start
    // its read concurrently with teardown so the writer can finish its bounded
    // flush and close, then withhold the close acknowledgment until after the
    // handler is observed still active.
    let client_reader = tokio::spawn(async move {
        let close = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.next().await {
                    Some(Ok(TungsteniteMessage::Close(close))) => break Ok(close),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break Err(error.to_string()),
                    None => break Err("stream ended before semantic close".to_string()),
                }
            }
        })
        .await
        .expect("close reaches reader within existing close budget");
        (client, close)
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.client_lifecycle(&joined.player_id).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("writer completes and unregisters before reader release");
    let (mut client, close) = client_reader.await.expect("client close reader");
    let activity = server.metrics().heartbeat_updates.load(Ordering::Relaxed);
    pause.release.notify_one();
    let completed_before_ack = tokio::time::timeout(Duration::from_millis(100), &mut handler)
        .await
        .is_ok();
    let _ = client.flush().await;
    if !completed_before_ack {
        tokio::time::timeout(Duration::from_secs(5), &mut handler)
            .await
            .expect("peer acknowledgment finishes handler")
            .expect("handler succeeds");
    }
    serve_task.abort();
    let _ = serve_task.await;
    eprintln!("SHUTDOWN_UNREAD_DATA completed_before_ack={completed_before_ack} close={close:?}");
    assert!(
        !completed_before_ack,
        "socket ownership must outlive the peer close acknowledgment"
    );
    let close = close
        .expect("unread inbound frames must not reset the semantic close")
        .expect("coded close");
    assert_eq!(u16::from(close.code), 4000);
    assert_eq!(close.reason, "server_shutdown");
    assert_eq!(
        server.metrics().heartbeat_updates.load(Ordering::Relaxed),
        activity
    );
    assert!(!server.has_active_socket_tasks());
}

#[tokio::test]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn late_close_reader_keeps_original_close_request_deadline() {
    let server = test_server().await;
    let UpgradedSocketPair {
        server_sink,
        _server_stream: server_stream,
        mut client,
        serve_task,
    } = UpgradedSocketPair::connect().await;
    let mut handler = tokio::spawn(handle_socket(
        server_sink.reunite(server_stream).expect("reunite socket"),
        server.track_socket_task(),
        "127.0.0.1:45569".parse().unwrap(),
        None,
        3,
        "late-shutdown-reader".to_string(),
    ));
    let joined = join_socket_audit_room(&mut client, "late-shutdown-reader", None).await;
    let pause = arm_receive_ownership_pause(joined.player_id);
    client
        .send(TungsteniteMessage::Text(
            serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
        ))
        .await
        .expect("select held inbound frame");
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .expect("reader holds selected frame");
    server.begin_shutdown_drain();
    assert_eq!(server.close_connections_for_shutdown(), 1);
    let close = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match client.next().await {
                Some(Ok(TungsteniteMessage::Close(close))) => break Ok(close),
                Some(Ok(_)) => {}
                Some(Err(error)) => break Err(error.to_string()),
                None => break Err("stream ended before writer close".to_string()),
            }
        }
    })
    .await
    .expect("writer sends close while reader is held")
    .expect("writer close reaches the client")
    .expect("coded close");
    assert_eq!(u16::from(close.code), 4000);
    assert_eq!(close.reason, "server_shutdown");
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.client_lifecycle(&joined.player_id).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("writer cleanup finishes");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    pause.release.notify_one();
    let settled = tokio::time::timeout(Duration::from_secs(3), &mut handler).await;
    tokio::time::resume();
    let _ = client.flush().await;
    if settled.is_err() {
        tokio::time::timeout(Duration::from_secs(5), &mut handler)
            .await
            .expect("cleanup after withheld acknowledgment")
            .expect("handler succeeds");
    }
    serve_task.abort();
    let _ = serve_task.await;
    settled
        .expect("late reader must use the first close request, not add a fresh four seconds")
        .expect("handler succeeds");
    assert!(!server.has_active_socket_tasks());
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn socket_failure_supervisor_panic_closes_registration_and_retains_tracking() {
    assert_socket_failure_closes_registration_and_retains_tracking(
        SocketFailureKind::SupervisorPanic,
    )
    .await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn socket_failure_reconnected_supervisor_panic_closes_registration_and_retains_tracking() {
    assert_socket_failure_closes_registration_and_retains_tracking(
        SocketFailureKind::SupervisorReconnected,
    )
    .await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn socket_failure_reader_abort_closes_registration_and_retains_tracking() {
    assert_socket_failure_closes_registration_and_retains_tracking(SocketFailureKind::ReaderAbort)
        .await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn socket_failure_writer_abort_closes_registration_and_retains_tracking() {
    assert_socket_failure_closes_registration_and_retains_tracking(SocketFailureKind::WriterAbort)
        .await;
}

#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn socket_failure_stats_abort_closes_registration_and_retains_tracking() {
    assert_socket_failure_closes_registration_and_retains_tracking(SocketFailureKind::StatsAbort)
        .await;
}

/// With per-core runtimes, the children of a connection report through their
/// runners (#2128), and the supervisor must see the same ends, also from
/// children that moved to a core.
#[cfg(all(feature = "core-runtimes", unix))]
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn socket_failures_on_a_core_close_registration_and_retain_tracking() {
    let kinds = [
        SocketFailureKind::SupervisorPanic,
        SocketFailureKind::SupervisorReconnected,
        SocketFailureKind::ReaderAbort,
        SocketFailureKind::WriterAbort,
        SocketFailureKind::StatsAbort,
    ];
    let count = kinds.len().try_into().unwrap();
    let min_connections = 3.try_into().unwrap();
    let cores = crate::websocket::CoreThreads::start(count, min_connections);
    let cores = cores.await.expect("a core for each kind");
    let failures = kinds.into_iter().zip(0..).map(|(kind, index)| {
        let core = cores.runtimes().core(index).expect("a core");
        let tasks = cores.handles()[usize::from(index)].metrics();
        check_socket_failure(
            kind,
            |server| server.run_larger_rooms_on(&cores),
            async move |lifecycle| {
                // The room is too small for a core.
                lifecycle.home().expect("a home").move_to(core);
                let children = if matches!(kind, SocketFailureKind::StatsAbort) {
                    3
                } else {
                    2
                };
                let moved = async {
                    while tasks.num_alive_tasks() < children {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                };
                let moved = tokio::time::timeout(Duration::from_secs(5), moved).await;
                moved.unwrap_or_else(|_| panic!("{kind:?}: some children did not move"));
            },
        )
    });
    futures_util::future::join_all(failures).await;
    cores.stop().await;
}

async fn assert_socket_failure_closes_registration_and_retains_tracking(kind: SocketFailureKind) {
    check_socket_failure(kind, |_| {}, async |_| {}).await;
}

/// `prepare` runs before the first connection, and `before_failure` when the
/// connection that will fail is in its room.
async fn check_socket_failure(
    kind: SocketFailureKind,
    prepare: impl FnOnce(&EnhancedGameServer),
    before_failure: impl AsyncFnOnce(&crate::server::ClientLifecycle),
) {
    // Unique, also when several tests run in one process.
    let thread = std::thread::current().id();
    let request_id = format!("socket-failure-audit-{kind:?}-{thread:?}");
    let injection = Arc::new(SocketFailureInjection {
        kind,
        player_id: std::sync::Mutex::new(None),
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    SOCKET_FAILURE_INJECTIONS.insert(request_id.clone(), Arc::clone(&injection));
    let mut config = ServerConfig::default();
    if matches!(kind, SocketFailureKind::StatsAbort) {
        config.websocket_config.delivery_stats_interval_secs = 1;
    }
    let server = test_server_with_config(config).await;
    prepare(&server);
    let UpgradedSocketPair {
        server_sink,
        _server_stream: server_stream,
        mut client,
        serve_task,
    } = UpgradedSocketPair::connect().await;
    let socket = server_sink.reunite(server_stream).expect("reunite socket");
    let handler = tokio::spawn(handle_socket(
        socket,
        server.track_socket_task(),
        "127.0.0.1:45556".parse().unwrap(),
        None,
        3,
        request_id,
    ));
    tokio::time::timeout(Duration::from_secs(5), injection.reached.notified())
        .await
        .expect("supervisor reached failure boundary");
    let transient_id = injection
        .player_id
        .lock()
        .unwrap()
        .expect("transient identity");
    let physical_lifecycle = server
        .client_lifecycle(&transient_id)
        .expect("physical lifecycle");
    #[cfg(all(feature = "core-runtimes", unix))]
    assert_eq!(
        physical_lifecycle.home().is_some(),
        server.core_runtimes().is_some(),
        "a connection has a home exactly when the server has core runtimes"
    );
    let player_id = if matches!(kind, SocketFailureKind::SupervisorReconnected) {
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            client: mut original_client,
            serve_task: original_serve_task,
        } = UpgradedSocketPair::connect().await;
        let original_handler = tokio::spawn(handle_socket(
            server_sink.reunite(server_stream).expect("original socket"),
            server.track_socket_task(),
            "127.0.0.1:45559".parse().unwrap(),
            None,
            3,
            "original-before-supervisor-failure".to_string(),
        ));
        let original =
            join_socket_audit_room(&mut original_client, "socket-failure-audit", None).await;
        drop(original_client);
        tokio::time::timeout(Duration::from_secs(5), original_handler)
            .await
            .expect("original unregister deadline")
            .expect("original caller");
        original_serve_task.abort();
        let _ = original_serve_task.await;
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&ClientMessage::Reconnect {
                    player_id: original.player_id,
                    room_id: original.room_id,
                    auth_token: original.reconnection_token.expect("original token"),
                })
                .unwrap()
                .into(),
            ))
            .await
            .expect("reconnect before supervisor failure");
        let restored_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = client
                    .next()
                    .await
                    .expect("reconnect stream")
                    .expect("reconnect frame");
                if let TungsteniteMessage::Text(text) = frame {
                    if let ServerMessage::Reconnected(reconnected) =
                        serde_json::from_str(&text).unwrap()
                    {
                        break reconnected.player_id;
                    }
                }
            }
        })
        .await
        .expect("reconnect baseline deadline");
        assert_eq!(restored_id, original.player_id);
        assert!(server.client_lifecycle(&transient_id).is_none());
        assert!(Arc::ptr_eq(
            &physical_lifecycle,
            &server
                .client_lifecycle(&restored_id)
                .expect("restored lifecycle")
        ));
        restored_id
    } else {
        join_socket_audit_room(&mut client, "socket-failure-audit", None)
            .await
            .player_id
    };
    before_failure(&physical_lifecycle).await;
    #[cfg(signal_fish_repository_tests)]
    let lifecycle_guard = if matches!(
        kind,
        SocketFailureKind::ReaderAbort | SocketFailureKind::WriterAbort
    ) {
        Some(physical_lifecycle.lock().await)
    } else {
        None
    };
    #[cfg(signal_fish_repository_tests)]
    let cleanup_attempts = physical_lifecycle.lock_attempt_count_for_test();
    #[cfg(signal_fish_repository_tests)]
    let held_reader = if matches!(
        kind,
        SocketFailureKind::SupervisorPanic | SocketFailureKind::WriterAbort
    ) {
        let pause = arm_receive_ownership_pause(player_id);
        client
            .send(TungsteniteMessage::Text(
                serde_json::to_string(&ClientMessage::Ping).unwrap().into(),
            ))
            .await
            .expect("hold reader during supervisor cleanup");
        tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
            .await
            .expect("reader holds a frame");
        Some(pause)
    } else {
        None
    };
    injection.release.notify_one();
    // Regression #826: a failed socket half cannot request its own close.
    // Hold the lifecycle until the surviving half has stopped live work.
    #[cfg(signal_fish_repository_tests)]
    if let Some(guard) = lifecycle_guard {
        tokio::time::timeout(
            Duration::from_secs(5),
            physical_lifecycle.wait_for_lock_attempt_after_for_test(cleanup_attempts),
        )
        .await
        .expect("supervisor starts ordered cleanup");
        if let Some(pause) = &held_reader {
            pause.release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), pause.finished.notified())
                .await
                .expect("writer abort must release the selected Ping before cleanup");
        } else {
            let close = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let frame = client
                        .next()
                        .await
                        .expect("close stream")
                        .expect("close frame");
                    if let TungsteniteMessage::Close(close) = frame {
                        break close.expect("coded close");
                    }
                }
            })
            .await
            .expect("reader abort must send Close before cleanup");
            assert_eq!(
                u16::from(close.code),
                CloseReason::Unregistered.websocket_close_code()
            );
        }
        assert!(server.client_lifecycle(&player_id).is_some());
        assert!(server.has_active_socket_tasks());
        drop(guard);
    }
    #[cfg(signal_fish_repository_tests)]
    if let Some(pause) = held_reader.filter(|_| matches!(kind, SocketFailureKind::SupervisorPanic))
    {
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.client_lifecycle(&player_id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("panic cleanup removed registration");
        let tracked_while_reader_held = server.has_active_socket_tasks();
        let supervisor_waits_for_reader = !handler.is_finished();
        pause.release.notify_one();
        assert!(
            tracked_while_reader_held,
            "tracking must outlive registration until the held reader ends"
        );
        assert!(
            supervisor_waits_for_reader,
            "supervisor must join the held reader before returning"
        );
    }
    // The client never answers the Close, so the server waits 4 s for it.
    tokio::time::timeout(Duration::from_secs(8), handler)
        .await
        .unwrap_or_else(|_| panic!("{kind:?}: failure cleanup deadline"))
        .expect("caller completed");
    let registered = server.client_lifecycle(&player_id).is_some();
    let tracked = server.has_active_socket_tasks();
    // Settle the pre-repair zombie before asserting so the red test
    // leaves no live socket tasks behind.
    if registered {
        server.unregister_client(&player_id).await;
    }
    let _ = client.close(None).await;
    serve_task.abort();
    let _ = serve_task.await;
    assert!(
        !registered,
        "{kind:?}: failed socket must unregister before its supervisor returns"
    );
    assert!(
        !tracked,
        "{kind:?}: all socket halves must finish before tracking ends"
    );
}

#[cfg(signal_fish_repository_tests)]
async fn assert_pending_admission_terminal_close(fail: bool, draining: bool) {
    let server = test_server().await;
    let addr = if fail {
        "127.0.0.1:45561"
    } else {
        "127.0.0.1:45560"
    }
    .parse()
    .unwrap();
    let (reached, release) = if fail {
        server.fail_admission_for_test(addr)
    } else {
        server.pause_admission_for_test(addr)
    };
    let UpgradedSocketPair {
        server_sink,
        _server_stream: server_stream,
        mut client,
        serve_task,
    } = UpgradedSocketPair::connect().await;
    let socket = server_sink.reunite(server_stream).expect("reunite socket");
    let mut handler = tokio::spawn(handle_socket(
        socket,
        server.track_socket_task(),
        addr,
        None,
        3,
        "pending-admission-shutdown-audit".to_string(),
    ));
    let exchange = std::panic::AssertUnwindSafe(async {
        tokio::time::timeout(Duration::from_secs(5), reached.notified())
            .await
            .expect("admission callback is pending");
        assert_eq!(
            server.metrics().active_connections.load(Ordering::Relaxed),
            1
        );
        assert!(server.has_active_socket_tasks());
        if fail {
            if draining {
                // The fault lands during the drain grace window, before
                // close fanout. Global shutdown still wins the close code.
                server.begin_shutdown_drain();
            }
            release.notify_one();
        } else {
            server.begin_shutdown_drain();
            assert_eq!(server.close_connections_for_shutdown(), 1);
        }
        let close = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client
                    .next()
                    .await
                    .expect("shutdown stream")
                    .expect("shutdown frame")
                {
                    TungsteniteMessage::Close(Some(close)) => break close,
                    TungsteniteMessage::Close(None) => {
                        panic!("shutdown close must carry a code")
                    }
                    _ => continue,
                }
            }
        })
        .await
        .expect("pending admission must receive its terminal close");
        assert_eq!(
            u16::from(close.code),
            if fail && !draining { 1011 } else { 4000 }
        );
        assert_eq!(
            close.reason,
            if fail && !draining {
                "admission_failed"
            } else {
                "server_shutdown"
            }
        );
        let _ = tokio::time::timeout(Duration::from_secs(5), client.flush()).await;
        tokio::time::timeout(Duration::from_secs(5), &mut handler)
            .await
            .expect("pending admission handler finishes")
            .expect("pending admission caller completes");
        assert_eq!(
            server.metrics().active_connections.load(Ordering::Relaxed),
            0
        );
        assert!(!server.has_active_socket_tasks());
        assert_eq!(
            server
                .wait_for_shutdown_connections(Duration::from_secs(1))
                .await,
            0
        );
    })
    .catch_unwind()
    .await;
    // Shutdown succeeds without opening the callback gate. The failure
    // cell opens it to inject the panic. Cleanup releases either gate.
    release.notify_one();
    if !handler.is_finished() {
        handler.abort();
        let _ = handler.await;
    }
    drop(client);
    server.begin_shutdown_drain();
    server.close_connections_for_shutdown();
    let _ = server
        .wait_for_shutdown_connections(Duration::from_secs(5))
        .await;
    serve_task.abort();
    let _ = serve_task.await;
    if let Err(panic) = exchange {
        std::panic::resume_unwind(panic);
    }
}

// Regression #839: a pending callback cannot delay the shutdown close.
#[tokio::test]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn shutdown_during_pending_admission_writes_4000_and_finishes_tracking() {
    assert_pending_admission_terminal_close(false, false).await;
}

// Callback failure reaches the client without rethrowing a production panic.
#[tokio::test]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn admission_callback_panic_writes_1011_and_finishes_tracking() {
    for draining in [false, true] {
        assert_pending_admission_terminal_close(true, draining).await;
    }
}

// Regression #839: registration cleanup also covers pre-reader unwinds.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn early_socket_supervisor_panic_unregisters_before_children_start() {
    let request_id = "early-supervisor-audit".to_string();
    let injection = Arc::new(SocketFailureInjection {
        kind: SocketFailureKind::SupervisorBeforeTasks,
        player_id: std::sync::Mutex::new(None),
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    SOCKET_FAILURE_INJECTIONS.insert(request_id.clone(), Arc::clone(&injection));
    let server = test_server().await;
    let UpgradedSocketPair {
        server_sink,
        _server_stream: server_stream,
        client,
        serve_task,
    } = UpgradedSocketPair::connect().await;
    let socket = server_sink.reunite(server_stream).expect("reunite socket");
    let handler = tokio::spawn(handle_socket(
        socket,
        server.track_socket_task(),
        "127.0.0.1:45557".parse().unwrap(),
        None,
        2,
        request_id,
    ));
    tokio::time::timeout(Duration::from_secs(5), injection.reached.notified())
        .await
        .expect("early failure boundary");
    let player_id = injection
        .player_id
        .lock()
        .unwrap()
        .expect("registered identity");
    assert!(server.client_lifecycle(&player_id).is_some());
    assert!(server.has_active_socket_tasks());
    injection.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), handler)
        .await
        .expect("early unwind cleanup deadline")
        .expect("caller completed");
    assert!(server.client_lifecycle(&player_id).is_none());
    assert!(!server.has_active_socket_tasks());
    assert_eq!(
        server.metrics().active_connections.load(Ordering::Relaxed),
        0
    );
    drop(client);
    serve_task.abort();
    let _ = serve_task.await;
}

// Runtime destruction cannot execute asynchronous teardown. This
// characterization pins why embedders must drain or discard the instance.
#[test]
#[cfg_attr(miri, ignore)]
fn runtime_loss_leaves_retained_server_state_unusable() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("first runtime");
    let (server, player_id, client, handler, serve_task) = runtime.block_on(async {
        let server = test_server().await;
        let UpgradedSocketPair {
            server_sink,
            _server_stream: server_stream,
            mut client,
            serve_task,
        } = UpgradedSocketPair::connect().await;
        let socket = server_sink.reunite(server_stream).expect("reunite socket");
        let handler = tokio::spawn(handle_socket(
            socket,
            server.track_socket_task(),
            "127.0.0.1:45558".parse().unwrap(),
            None,
            2,
            "runtime-loss-audit".to_string(),
        ));
        let player_id = join_socket_audit_room(
            &mut client,
            "runtime-loss-audit",
            Some("RLOSS1".to_string()),
        )
        .await
        .player_id;
        assert!(server.has_active_socket_tasks());
        (server, player_id, client, handler, serve_task)
    });
    drop(runtime);
    assert!(
        handler.is_finished(),
        "runtime destruction terminates the caller"
    );
    assert!(
        serve_task.is_finished(),
        "runtime destruction terminates the listener"
    );
    assert!(
        !server.has_active_socket_tasks(),
        "no socket task survives runtime loss"
    );
    let replacement_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("inspection runtime");
    replacement_runtime.block_on(async {
        assert!(
            server.client_lifecycle(&player_id).is_some(),
            "registration outlives the lost runtime"
        );
        let room = server
            .database()
            .get_room("runtime-loss-audit", "RLOSS1")
            .await
            .unwrap()
            .expect("retained room");
        assert!(
            room.players.contains_key(&player_id),
            "room membership also outlives runtime loss"
        );
        assert_eq!(
            server.metrics().active_connections.load(Ordering::Relaxed),
            1
        );
    });
    // Discard all stale state. This test does not endorse reconnecting it
    // under the inspection runtime.
    drop(client);
    drop(server);
    drop(replacement_runtime);
}

fn ledger_data(seq: u64) -> crate::coordination::outbound_queue::OutboundData {
    class_ledger_data(seq, crate::protocol::DeliveryClass::Reliable, None)
}

fn class_ledger_data(
    seq: u64,
    class: crate::protocol::DeliveryClass,
    key: Option<u32>,
) -> crate::coordination::outbound_queue::OutboundData {
    let from_player = PlayerId::from_u128(9);
    let room_id = crate::protocol::RoomId::from_u128(11);
    crate::coordination::outbound_queue::OutboundData::new(
        Arc::new(ServerMessage::GameData {
            from_player,
            data: serde_json::json!({ "n": seq }),
            seq: Some(seq),
            epoch: Some(1),
            class: Some(class),
            key,
            sender_index: None,
        }),
        crate::coordination::outbound_queue::DataDeliveryMetadata {
            class,
            key,
            from_player,
            room_id,
            epoch: 1,
            seq,
        },
    )
}

/// Issue #274: a graceful teardown must never write the queue that sits
/// behind a socket write which was abandoned in flight.
///
/// The live write loop runs inside the close `select!`, so a close request
/// cancels it wherever it is — including while a socket write owns one
/// queued payload. That payload's wire position is then unknown, and the
/// close flush used to keep writing everything queued behind it. The
/// recipient then observes a delivered sequence that skips a sequence no
/// `DeliveryReport` ever described: the unexplained mid-stream hole issue
/// #274 recorded (`expected 90, got 91`).
///
/// Both halves run against a real upgraded socket, so the oracle is the
/// bytes the client actually received.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn close_flush_never_writes_the_queue_behind_an_abandoned_write() {
    const QUEUED: u64 = 3;
    for reason in [
        None,
        Some(CloseReason::Shutdown),
        Some(CloseReason::AuthTimeout),
        Some(CloseReason::SlowConsumer),
        Some(CloseReason::ActivityTimeout),
        Some(CloseReason::IdleTimeout),
        Some(CloseReason::RoomInactive),
        Some(CloseReason::InboundRateLimited),
        Some(CloseReason::OutboundMessageTooLarge),
        Some(CloseReason::Kicked),
        Some(CloseReason::Unregistered),
    ] {
        for (abandoned_in_flight, mut expected_written, context) in [
            (false, vec![1, 2, 3], "healthy teardown flushes its queue"),
            (
                true,
                Vec::new(),
                "teardown after an abandoned in-flight write writes nothing behind it",
            ),
        ] {
            let discard_by_policy = matches!(
                reason,
                Some(CloseReason::SlowConsumer | CloseReason::OutboundMessageTooLarge)
            );
            if discard_by_policy {
                expected_written.clear();
            }
            let server = test_server().await;
            let player_id = PlayerId::from_u128(9);
            let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
            tx.set_protocol_version(3);
            for seq in 1..=QUEUED + u64::from(abandoned_in_flight) {
                tx.try_enqueue_data(ledger_data(seq))
                    .unwrap_or_else(|_| panic!("{context}: queue seq {seq}"));
            }

            let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
            let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
            if abandoned_in_flight {
                // Cancel the selected first payload before the sink accepts it.
                // The queue now starts at seq 2, which cannot legally reach the
                // client without seq 1 or an exact omission report.
                let selected = rx.try_recv().expect("select seq 1 for its socket write");
                assert_eq!(selected.metadata.expect("stamped payload").seq, 1);
                drop(selected);
                let accounting = crate::websocket::sending::SendAccounting::new(
                    &rx,
                    &server,
                    &probe_state,
                    player_id,
                    Some(crate::protocol::DeliveryClass::Reliable),
                );
                drop(accounting);
            }

            let mut pair = UpgradedSocketPair::connect().await;
            let mut batcher = MessageBatcher::new(1, 1);
            finalize_closed_connection(
                &mut pair.server_sink,
                &mut rx,
                &mut batcher,
                reason,
                &player_id,
                &server,
                &close_signal,
                &probe_state,
                Duration::from_secs(5),
            )
            .await;

            let written = pair.drain_written_game_data().await;
            assert_eq!(
                written, expected_written,
                "{context}: close reason {reason:?} must preserve the stream prefix"
            );
            let expected_dropped = if abandoned_in_flight || discard_by_policy {
                QUEUED
            } else {
                0
            } + u64::from(abandoned_in_flight);
            assert_eq!(
                server
                    .metrics()
                    .websocket_messages_dropped
                    .load(Ordering::Relaxed),
                expected_dropped,
                "{context}: abandoned payloads must be counted, never lost silently"
            );
            pair.shutdown().await;
        }
    }
}

/// The timer path must enforce the same write budget as queued reports.
/// A real non-reading peer holds bytes in the sink; virtual time makes the
/// expiry deterministic and avoids waiting for an unrelated heartbeat.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn idle_omission_report_write_expires_on_a_stalled_socket() {
    let server = test_server().await;
    let player_id = PlayerId::from_u128(9);
    let (tx, rx) = crate::coordination::outbound_queue::channel(16, 16);
    tx.set_protocol_version(3);
    assert!(rx.record_unsupported_format(ledger_data(1).metadata.expect("stamped fixture")));
    let mut pair = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(
        CLIENT_CLAMPED_RECV_BUFFER_BYTES,
    ))
    .await;
    pair.stall_server_sink().await;
    tokio::time::pause();
    let budget = Duration::from_millis(20);
    let (close_signal, _listener) = ConnectionCloseSignal::channel();
    {
        let write = write_idle_unsupported_report(
            &mut pair.server_sink,
            &rx,
            &player_id,
            &server,
            &close_signal,
            budget,
        );
        tokio::pin!(write);
        assert!(futures_util::poll!(write.as_mut()).is_pending());
        tokio::time::advance(budget).await;
        assert!(
            matches!(
                tokio::time::timeout(Duration::from_millis(2), write).await,
                Ok(Err(QueueWriteError::SojournExpired))
            ),
            "an idle report must stop at its deadline once the timer driver runs"
        );
    }
    assert_eq!(
        close_signal.requested_reason(),
        Some(CloseReason::SlowConsumer)
    );
    assert!(
        rx.pending_unsupported_report().is_some(),
        "an incomplete write must preserve exact omission evidence"
    );
    assert_eq!(
        server
            .metrics()
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        1
    );
    pair.shutdown().await;
}

/// Cancellation may leave the report inside SplitSink even though its
/// ledger commit did not run. Teardown must not enqueue a second copy.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn canceled_idle_report_is_not_replayed_when_the_peer_recovers() {
    let server = test_server().await;
    let player_id = PlayerId::from_u128(9);
    let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
    tx.set_protocol_version(3);
    assert!(rx.record_unsupported_format(ledger_data(1).metadata.expect("stamped fixture")));
    let expected_report = rx
        .pending_unsupported_report()
        .expect("exact pending report");
    tx.try_enqueue_data(ledger_data(2))
        .expect("queue successor behind report");
    let mut pair = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(
        CLIENT_CLAMPED_RECV_BUFFER_BYTES,
    ))
    .await;
    // This raw frame is transport pressure, not a valid game-data frame.
    // The oracle below covers exact report bytes and terminal ordering.
    let pressure_frames = pair.stall_server_sink().await;
    tokio::time::pause();
    let budget = Duration::from_millis(20);
    let (close_signal, _listener) = ConnectionCloseSignal::channel();
    {
        let write = write_idle_unsupported_report(
            &mut pair.server_sink,
            &rx,
            &player_id,
            &server,
            &close_signal,
            budget,
        );
        tokio::pin!(write);
        assert!(futures_util::poll!(write.as_mut()).is_pending());
        tokio::time::advance(budget).await;
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(2), write).await,
            Ok(Err(QueueWriteError::SojournExpired))
        ));
    }
    assert!(
        rx.pending_unsupported_report().is_some(),
        "unconfirmed evidence must remain available"
    );
    tokio::time::resume();
    let UpgradedSocketPair {
        mut server_sink,
        mut client,
        serve_task,
        ..
    } = pair;
    let drain = tokio::spawn(async move {
        let mut reports = Vec::new();
        let mut binary_frames = 0;
        while let Some(frame) = client.next().await {
            match frame.expect("client stream stays decodable") {
                TungsteniteMessage::Text(text) => {
                    match serde_json::from_str::<ServerMessage>(&text)
                        .expect("server frame decodes")
                    {
                        ServerMessage::DeliveryReport(report) => reports.push(*report),
                        ServerMessage::Error { .. } => {}
                        other => {
                            panic!("later gameplay must not pass the canceled report: {other:?}")
                        }
                    }
                }
                TungsteniteMessage::Binary(bytes) => {
                    assert_eq!(bytes.len(), 8 << 20);
                    assert!(bytes.iter().all(|byte| *byte == 0));
                    binary_frames += 1;
                }
                TungsteniteMessage::Close(Some(close)) => {
                    assert_eq!(u16::from(close.code), 4002);
                    assert_eq!(binary_frames, pressure_frames);
                    return reports;
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        panic!("server must send a coded close");
    });
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let mut batcher = MessageBatcher::new(1, 1);
    finalize_closed_connection(
        &mut server_sink,
        &mut rx,
        &mut batcher,
        Some(CloseReason::SlowConsumer),
        &player_id,
        &server,
        &close_signal,
        &probe_state,
        budget,
    )
    .await;
    let reports = tokio::time::timeout(Duration::from_secs(10), drain)
        .await
        .expect("recovering peer drains close")
        .expect("client task succeeds");
    serve_task.abort();
    let _ = serve_task.await;
    assert!(rx.report_write_is_ambiguous());
    assert!(
        rx.pending_unsupported_report().is_some(),
        "teardown must preserve unconfirmed evidence without retrying it"
    );
    assert_eq!(
        reports,
        vec![expected_report],
        "the sink-retained report must reach the peer exactly once with unchanged attribution"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn idle_omission_report_commits_only_the_written_ranges() {
    for budget in [Duration::from_secs(5), Duration::ZERO] {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, rx) = crate::coordination::outbound_queue::channel(16, 16);
        tx.set_protocol_version(3);
        let (close_signal, _listener) = ConnectionCloseSignal::channel();
        let mut pair = UpgradedSocketPair::connect().await;
        assert!(!write_idle_unsupported_report(
            &mut pair.server_sink,
            &rx,
            &player_id,
            &server,
            &close_signal,
            budget,
        )
        .await
        .expect("an empty report needs no write"));
        for seq in 1..=2 {
            assert!(
                rx.record_unsupported_format(ledger_data(seq).metadata.expect("stamped fixture"))
            );
        }
        assert!(write_idle_unsupported_report(
            &mut pair.server_sink,
            &rx,
            &player_id,
            &server,
            &close_signal,
            budget,
        )
        .await
        .expect("a healthy recipient accepts its pending report"));
        assert!(rx.pending_unsupported_report().is_none());
        assert_eq!(close_signal.requested_reason(), None);
        let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
            .await
            .expect("report must reach client")
            .expect("open socket")
            .expect("valid frame");
        let TungsteniteMessage::Text(text) = frame else {
            panic!("expected report text, got {frame:?}");
        };
        let ServerMessage::DeliveryReport(report) =
            serde_json::from_str(&text).expect("valid report")
        else {
            panic!("expected report, got {text}");
        };
        assert_eq!(report.gaps.len(), 1);
        assert_eq!((report.gaps[0].from_seq, report.gaps[0].to_seq), (1, 2));
        assert_eq!(report.per_class.reliable.unsupported_format, 2);
        pair.shutdown().await;
    }
}

/// Every application frame that reaches the wire charges its exact
/// payload length to the server-wide egress counter: the recipient-side
/// twin of the sender-side relay-bytes admission counter, and the
/// capacity runner's egress sample. The oracle is the bytes the client
/// actually received on a real upgraded socket — not the frames the
/// server materialized.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn every_written_application_frame_charges_its_exact_egress_bytes() {
    const QUEUED: u64 = 3;
    let server = test_server().await;
    let player_id = PlayerId::from_u128(9);
    let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
    for seq in 1..=QUEUED {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }

    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

    let mut pair = UpgradedSocketPair::connect().await;
    let mut batcher = MessageBatcher::new(1, 1);
    finalize_closed_connection(
        &mut pair.server_sink,
        &mut rx,
        &mut batcher,
        None,
        &player_id,
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(5),
    )
    .await;

    // Sum every application payload byte the client observed, so the
    // counter must equal the wire, not the queue.
    let mut observed = 0u64;
    let mut observed_frames = 0u64;
    while let Some(frame) = pair.client.next().await {
        match frame.expect("client frame") {
            TungsteniteMessage::Text(text) => {
                observed += text.len() as u64;
                observed_frames += 1;
            }
            TungsteniteMessage::Binary(bytes) => {
                observed += bytes.len() as u64;
                observed_frames += 1;
            }
            TungsteniteMessage::Close(_) => break,
            _ => {}
        }
    }
    assert_eq!(
        observed_frames, QUEUED,
        "the drain must observe every queued data frame"
    );
    assert_eq!(
        server
            .metrics()
            .websocket_egress_bytes_total
            .load(Ordering::Relaxed),
        observed,
        "egress bytes must equal the application payload bytes the client received"
    );
    assert!(observed > 0, "the fixture must carry non-empty payloads");
    pair.shutdown().await;
}

/// Issue #832: run the complete spawned handle_socket writer through the
/// v3 route. The test gate holds it between selections, so every selection
/// sees one fresh priority control while reliable data remains queued.
#[tokio::test(start_paused = true)]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn test_live_writer_priority_controls_expire_reliable_unbatched() {
    run_live_writer_priority_control_history(false).await;
}

#[tokio::test(start_paused = true)]
#[cfg(signal_fish_repository_tests)]
#[cfg_attr(miri, ignore)]
async fn test_live_writer_priority_controls_expire_reliable_batched() {
    run_live_writer_priority_control_history(true).await;
}

#[cfg(signal_fish_repository_tests)]
async fn run_live_writer_priority_control_history(batching_enabled: bool) {
    tokio::time::resume();
    let mut config = ServerConfig::default();
    config.websocket_config.enable_batching = batching_enabled;
    config.websocket_config.batch_size = 4;
    config.websocket_config.batch_interval_ms = 1;
    config.websocket_config.max_sojourn_ms = 5_000;
    config.websocket_config.server_ping_interval_secs = 0;
    config.websocket_config.idle_timeout_secs = 0;
    config.websocket_config.auth_timeout_secs = 60;
    config.websocket_config.control_queue_capacity = 2;
    config.websocket_config.send_queue_capacity = 4;
    let server = test_server_with_config(config).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind live writer listener");
    let addr = listener.local_addr().expect("live writer address");
    let app = super::super::routes::create_standalone_router("http://localhost:3000")
        .with_state(Arc::clone(&server));
    let serve_task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve live writer test");
    });
    let (mut client, _) = tokio::time::timeout(
        Duration::from_secs(10),
        connect_async(format!("ws://{addr}/v3/ws")),
    )
    .await
    .expect("live writer connect deadline")
    .expect("live writer connect");
    let auth = ClientMessage::Authenticate {
        app_id: "public".into(),
        connect_token: None,
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: Some(3),
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        game_data_codecs: None,
    };
    client
        .send(TungsteniteMessage::Text(
            serde_json::to_string(&auth).expect("serialize auth").into(),
        ))
        .await
        .expect("authenticate live writer");
    let handshake_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let frame = tokio::time::timeout_at(handshake_deadline, client.next())
            .await
            .expect("v3 auth response deadline")
            .expect("v3 auth stream open")
            .expect("v3 auth frame decodes");
        if let TungsteniteMessage::Text(text) = frame {
            if matches!(
                serde_json::from_str::<ServerMessage>(&text).expect("v3 auth JSON"),
                ServerMessage::ProtocolInfo(_)
            ) {
                break;
            }
        }
    }
    let join = ClientMessage::JoinRoom {
        game_name: "writer-starvation".into(),
        room_code: None,
        player_name: "recipient".into(),
        max_players: Some(2),
        supports_authority: Some(true),
        relay_transport: None,
        password: None,
        join_only: None,
    };
    client
        .send(TungsteniteMessage::Text(
            serde_json::to_string(&join).expect("serialize join").into(),
        ))
        .await
        .expect("join live writer room");
    let join_deadline = Instant::now() + Duration::from_secs(10);
    let (player_id, room_id) = loop {
        let frame = tokio::time::timeout_at(join_deadline, client.next())
            .await
            .expect("live writer join deadline")
            .expect("join stream open")
            .expect("join frame decodes");
        if let TungsteniteMessage::Text(text) = frame {
            if let ServerMessage::RoomJoined(payload) =
                serde_json::from_str::<ServerMessage>(&text).expect("join JSON")
            {
                break (payload.player_id, payload.room_id);
            }
        }
    };
    assert!(
        server.client_supports_v3(&player_id),
        "true v3 writer is negotiated"
    );
    let registration = arm_writer_selection_pause(player_id);
    let pause = &registration.pause;
    server
        .send_error_to_player(&player_id, "writer bootstrap".into(), None)
        .await
        .expect("wake writer with bootstrap control");
    tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
        .await
        .expect("live writer reaches selection gate");
    let queue = pause
        .queue
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .expect("armed gate exposes real registered queue")
        .clone();
    // A pending join advisory can reach the gate before the bootstrap.
    // Drain each finite bootstrap selection under the gate first. Queue
    // depth zero proves all bootstrap writes completed before data admission.
    for _ in 0..8 {
        if queue.depth_and_oldest().0 == 0 {
            break;
        }
        pause.release.notify_one();
        tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
            .await
            .expect("bootstrap writer selection completes");
    }
    assert_eq!(
        queue.depth_and_oldest().0,
        0,
        "bootstrap queue is fully drained"
    );
    let bootstrap_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let frame = tokio::time::timeout_at(bootstrap_deadline, client.next())
            .await
            .expect("bootstrap frame deadline")
            .expect("bootstrap stream open")
            .expect("bootstrap frame decodes");
        if let TungsteniteMessage::Text(text) = frame {
            if matches!(serde_json::from_str::<ServerMessage>(&text)
                    .expect("bootstrap JSON"), ServerMessage::Error { message, .. }
                    if message == "writer bootstrap")
            {
                break;
            }
        }
    }
    tokio::time::pause();
    let reliable = crate::coordination::outbound_queue::OutboundData::new(
        Arc::new(ServerMessage::GameData {
            from_player: player_id,
            data: serde_json::json!({"n": 1}),
            seq: Some(1),
            epoch: Some(1),
            class: Some(crate::protocol::DeliveryClass::Reliable),
            key: None,
            sender_index: None,
        }),
        crate::coordination::outbound_queue::DataDeliveryMetadata {
            from_player: player_id,
            room_id,
            epoch: 1,
            seq: 1,
            class: crate::protocol::DeliveryClass::Reliable,
            key: None,
        },
    );
    queue
        .try_enqueue_data(reliable)
        .expect("reliable enters the actual writer queue");
    for round in 0..2 {
        tokio::time::advance(Duration::from_secs(2)).await;
        queue
            .try_enqueue_control(Arc::new(ServerMessage::Error {
                message: format!("live fresh control {round}"),
                error_code: None,
            }))
            .expect("one fresh priority control has capacity");
        assert_eq!(
            queue.depth_and_oldest().0,
            2,
            "exactly one resident reliable and one fresh control before selection"
        );
        pause.release.notify_one();
        // Reactor waits use real time. This keeps the queue ages set above
        // without auto-advancing unrelated I/O deadlines.
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(10), pause.reached.notified())
            .await
            .expect("true writer completes the fresh control selection");
        let frame = tokio::time::timeout(Duration::from_secs(10), client.next())
            .await
            .expect("live control frame deadline")
            .expect("live control stream open")
            .expect("live control frame decodes");
        let TungsteniteMessage::Text(text) = frame else {
            panic!("expected live control text");
        };
        assert!(
            matches!(serde_json::from_str::<ServerMessage>(&text).expect("control JSON"),
                ServerMessage::Error { message, .. } if message == format!("live fresh control {round}")),
            "true writer keeps fresh controls first before reliable age expires"
        );
        assert_eq!(
            queue.depth_and_oldest().0,
            1,
            "reliable remains resident after control"
        );
        tokio::time::pause();
    }
    queue
        .try_enqueue_control(Arc::new(ServerMessage::Error {
            message: "live fresh control 2".into(),
            error_code: None,
        }))
        .expect("third bounded priority control enters before deadline");
    assert_eq!(queue.depth_and_oldest().0, 2);
    // Keep the selection gate held: only the independently wired outer
    // watcher can terminate the real writer at this boundary.
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    let drain_deadline = Instant::now() + Duration::from_secs(10);
    let (mut leaked_data, mut late_control, mut close_code) = (0, false, None);
    while let Some(frame) = tokio::time::timeout_at(drain_deadline, client.next())
        .await
        .expect("live writer must close at reliable deadline")
    {
        match frame.expect("live close stream remains decodable") {
            TungsteniteMessage::Text(text) => {
                match serde_json::from_str::<ServerMessage>(&text).expect("live close JSON") {
                    ServerMessage::GameData { .. } => leaked_data += 1,
                    ServerMessage::Error { message, .. } if message == "live fresh control 2" => {
                        late_control = true
                    }
                    _ => {}
                }
            }
            TungsteniteMessage::Close(close) => {
                close_code = Some(close.expect("live semantic close").code);
                break;
            }
            _ => {}
        }
    }
    drop(registration);
    drop(queue);
    let _drain = server.begin_shutdown_drain();
    server.close_connections_for_shutdown();
    let remaining = server
        .wait_for_shutdown_connections(
            crate::websocket::registered_connection_shutdown_settle_timeout(),
        )
        .await;
    serve_task.abort();
    let _ = serve_task.await;
    assert_eq!(remaining, 0, "live handler finishes before dropping server");
    assert_eq!(
        close_code,
        Some(4002.into()),
        "batching={batching_enabled}: live writer closes slow consumer"
    );
    assert_eq!(leaked_data, 0, "expired reliable never reaches client");
    assert!(
        !late_control,
        "fresh priority control cannot survive expired resident reliable"
    );
    assert_eq!(
        server
            .metrics()
            .delivery_metrics_by_class()
            .reliable
            .abandoned,
        1,
        "true writer abandons reliable exactly once"
    );
    assert_eq!(
        server
            .metrics()
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        1,
        "true writer records one slow-consumer close"
    );
}

/// Issue #832: exercise the production receive and write functions over
/// TCP with one fresh priority control before each selection. This covers
/// both queue receive modes, but does not run handle_socket's outer select.
/// The clock is paused only to age the resident data. Real socket I/O uses
/// the running clock so reactor readiness cannot advance virtual deadlines.
#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_priority_controls_cannot_hide_reliable_socket_deadline_unbatched() {
    run_priority_control_socket_case(
        Some(crate::protocol::DeliveryClass::Reliable),
        0,
        true,
        false,
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_priority_controls_cannot_hide_reliable_socket_deadline_batched() {
    run_priority_control_socket_case(
        Some(crate::protocol::DeliveryClass::Reliable),
        0,
        true,
        true,
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_priority_control_socket_deadline_positive_controls() {
    for (class, age_ms) in [
        (Some(crate::protocol::DeliveryClass::Reliable), 1),
        (Some(crate::protocol::DeliveryClass::Latest), 10_000),
        (Some(crate::protocol::DeliveryClass::Volatile), 10_000),
        (None, 10_000),
    ] {
        for batching_enabled in [false, true] {
            run_priority_control_socket_case(
                class,
                age_ms,
                false,
                batching_enabled,
                Duration::from_secs(5),
            )
            .await;
        }
    }
}

#[tokio::test(start_paused = true)]
#[cfg_attr(miri, ignore)]
async fn test_priority_control_socket_disabled_deadline_keeps_reliable_data() {
    for batching_enabled in [false, true] {
        run_priority_control_socket_case(
            Some(crate::protocol::DeliveryClass::Reliable),
            10_000,
            false,
            batching_enabled,
            Duration::ZERO,
        )
        .await;
    }
}

async fn run_priority_control_socket_case(
    data_class: Option<crate::protocol::DeliveryClass>,
    age_ms: u64,
    expect_expiry: bool,
    batching_enabled: bool,
    max_sojourn: Duration,
) {
    {
        tokio::time::resume();
        let server = test_server().await;
        let mut pair = UpgradedSocketPair::connect().await;
        let (tx, mut rx) = crate::coordination::outbound_queue::channel(4, 1);
        tx.set_protocol_version(3);
        let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
        let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
        let player_id = PlayerId::from_u128(9);
        let mut batcher = MessageBatcher::new(4, 1);
        tokio::time::pause();
        if let Some(class) = data_class {
            tx.try_enqueue_data(class_ledger_data(
                1,
                class,
                (class == crate::protocol::DeliveryClass::Latest).then_some(7),
            ))
            .expect("queue the resident data frame");
        }
        tokio::time::advance(Duration::from_millis(age_ms)).await;
        tokio::time::resume();

        let mut controls_written = 0;
        let mut write_error = None;
        for round in 0..3 {
            if expect_expiry {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(2)).await;
                tokio::time::resume();
            }
            // Capacity is one and every round adds exactly one control.
            // Refill before selection rather than after a client ACK:
            // an ACK would let the writer drain data before the refill.
            tx.try_enqueue_control(Arc::new(ServerMessage::Error {
                message: format!("fresh control {round}"),
                error_code: None,
            }))
            .expect("bounded control lane has one free slot");
            let selected = if batching_enabled {
                rx.recv_batched(4, Duration::from_millis(1)).await
            } else {
                rx.recv().await
            }
            .expect("receive succeeds")
            .expect("control is ready");
            assert!(selected.is_control(), "fresh control retains priority");
            let result = send_queued(
                &mut pair.server_sink,
                selected,
                None,
                &rx,
                &player_id,
                &server,
                &close_signal,
                &probe_state,
                max_sojourn,
                WritePhase::Live,
            )
            .await;
            if let Err(error) = result {
                write_error = Some(error);
                break;
            }
            let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
                .await
                .expect("healthy client receives the written control")
                .expect("client stream is open")
                .expect("client frame decodes");
            let TungsteniteMessage::Text(text) = frame else {
                panic!("expected control text, got {frame:?}");
            };
            let message: ServerMessage = serde_json::from_str(&text).expect("control JSON");
            assert!(matches!(message, ServerMessage::Error { message, .. }
                    if message == format!("fresh control {round}")));
            controls_written += 1;
        }

        let reason = close_signal.requested_reason();
        let remaining = rx.len();
        // A healthy queue still delivers its reliable data after the
        // finite controls stop. Both modes write it through the live
        // writer's own selection write, as handle_socket does.
        let mut data_written = false;
        if !expect_expiry && data_class.is_some() {
            let selected = if batching_enabled {
                rx.recv_batched(4, Duration::from_millis(1)).await
            } else {
                rx.recv().await
            }
            .expect("receive resident data")
            .expect("resident data exists");
            let lifecycle = ClientLifecycle::for_test(player_id);
            write_live_selection(
                &mut pair.server_sink,
                &mut batcher,
                &mut rx,
                selected,
                &lifecycle,
                &server,
                &close_signal,
                &probe_state,
                max_sojourn,
            )
            .await
            .expect("healthy resident data reaches the sink");
            let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
                .await
                .expect("client receives resident data")
                .expect("client stream remains open")
                .expect("data frame decodes");
            let TungsteniteMessage::Text(text) = frame else {
                panic!("expected data text, got {frame:?}");
            };
            let message: ServerMessage = serde_json::from_str(&text).expect("data JSON");
            data_written = matches!(message, ServerMessage::GameData { data, .. }
                    if data.get("n").and_then(serde_json::Value::as_u64) == Some(1));
        }
        pair.shutdown().await;
        tokio::time::pause();
        let context = format!("batching={batching_enabled}, class={data_class:?}, age_ms={age_ms}");
        if expect_expiry {
            assert_eq!(reason, Some(CloseReason::SlowConsumer),
                    "{context}: fresh control must not hide expired resident reliable data; controls_written={controls_written}, remaining={remaining}, error={write_error:?}");
            assert_eq!(
                controls_written, 2,
                "{context}: controls before the reliable deadline must reach the client"
            );
            assert!(
                write_error.is_some(),
                "{context}: expired backlog stops the write"
            );
            assert_eq!(
                remaining, 1,
                "{context}: resident reliable frame stays accountable"
            );
        } else {
            assert_eq!(reason, None, "{context}: healthy traffic remains connected");
            assert!(
                write_error.is_none(),
                "{context}: healthy controls write successfully"
            );
            assert_eq!(
                controls_written, 3,
                "{context}: every bounded control reaches the client"
            );
            if data_class.is_some() {
                assert!(data_written, "{context}: resident data reaches the client");
            }
        }
    }
}

/// Issue #832: a reliable frame behind a latest frame must expire while
/// recv_batched still waits to fill its batch. No payload is selected.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_reliable_watchdog_closes_socket_during_batch_wait() {
    use super::super::batching::guard_reliable_sojourn;
    let server = test_server().await;
    let pair = UpgradedSocketPair::connect().await;
    let player_id = PlayerId::from_u128(9);
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(4, 1, server.metrics());
    tx.set_protocol_version(3);
    let (close_signal, _listener) = ConnectionCloseSignal::channel();
    let (probe_state, _updates) = lite_watch::channel(PingProbeState::default());
    tokio::time::pause();
    let budget = Duration::from_millis(20);
    tx.try_enqueue_data(class_ledger_data(
        1,
        crate::protocol::DeliveryClass::Latest,
        Some(7),
    ))
    .expect("queue latest before reliable");
    tx.try_enqueue_data(ledger_data(2))
        .expect("queue reliable behind latest");
    {
        let expired = std::pin::pin!(rx.reliable_sojourn_expired(budget));
        let operation = std::pin::pin!(rx.recv_batched(4, Duration::from_secs(3600)));
        let guarded = guard_reliable_sojourn(
            expired,
            operation,
            &player_id,
            &server,
            &close_signal,
            budget,
        );
        tokio::pin!(guarded);
        assert!(
            futures_util::poll!(guarded.as_mut()).is_pending(),
            "undersized batch must still wait before reliable expires"
        );
        tokio::time::advance(budget).await;
        assert!(
            matches!(guarded.await, Err(QueueWriteError::SojournExpired)),
            "resident reliable deadline must interrupt the batch wait"
        );
    }
    assert_eq!(rx.len(), 2, "unselected data remains accountable");
    assert_eq!(
        close_signal.requested_reason(),
        Some(CloseReason::SlowConsumer)
    );
    tokio::time::resume();
    assert_watchdog_socket_teardown(
        pair,
        &mut rx,
        &player_id,
        &server,
        &close_signal,
        &probe_state,
        0,
        2,
    )
    .await;
}

/// Issue #832: reliable data can arrive after a control or Ping write
/// stalls. The resident-age watcher must wake while that write owns the
/// sink. A clamped, non-reading peer proves real TCP backpressure first.
#[tokio::test]
#[cfg_attr(miri, ignore)]
async fn test_reliable_arrival_interrupts_stalled_control_and_ping_socket_writes() {
    use super::super::batching::guard_reliable_sojourn;
    for ping in [false, true] {
        let server = test_server().await;
        let player_id = PlayerId::from_u128(9);
        let (tx, mut rx) =
            crate::coordination::outbound_queue::channel_with_metrics(4, 1, server.metrics());
        tx.set_protocol_version(3);
        let (close_signal, _listener) = ConnectionCloseSignal::channel();
        let (probe_state, _updates) = lite_watch::channel(PingProbeState::default());
        let mut pair = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(
            CLIENT_CLAMPED_RECV_BUFFER_BYTES,
        ))
        .await;
        let pressure_frames = pair.stall_server_sink().await;
        tokio::time::pause();
        let budget = Duration::from_millis(20);
        if !ping {
            tx.try_enqueue_control(Arc::new(ServerMessage::Error {
                message: "stalled fresh control".into(),
                error_code: None,
            }))
            .expect("queue fresh control");
        }
        let selected = if ping {
            None
        } else {
            Some(
                rx.recv()
                    .await
                    .expect("receive fresh control")
                    .expect("control ready"),
            )
        };
        {
            let operation = async {
                if let Some(selected) = selected {
                    // Disable the selected-write budget to isolate the
                    // independent watcher and its enqueue notification.
                    send_queued(
                        &mut pair.server_sink,
                        selected,
                        None,
                        &rx,
                        &player_id,
                        &server,
                        &close_signal,
                        &probe_state,
                        Duration::ZERO,
                        WritePhase::Live,
                    )
                    .await
                    .map_err(|_| ())
                } else {
                    pair.server_sink
                        .send(Message::Ping(vec![1_u8; 8].into()))
                        .await
                        .map_err(|_| ())
                }
            };
            let operation = std::pin::pin!(operation);
            let expired = std::pin::pin!(rx.reliable_sojourn_expired(budget));
            let guarded = guard_reliable_sojourn(
                expired,
                operation,
                &player_id,
                &server,
                &close_signal,
                budget,
            );
            tokio::pin!(guarded);
            assert!(
                futures_util::poll!(guarded.as_mut()).is_pending(),
                "ping={ping}: operation must stall while queue has no reliable frame"
            );
            tokio::time::advance(budget * 2).await;
            assert!(
                futures_util::poll!(guarded.as_mut()).is_pending(),
                "ping={ping}: empty reliable queue must not expire"
            );
            tx.try_enqueue_data(ledger_data(1))
                .expect("reliable arrives during stalled write");
            assert!(
                futures_util::poll!(guarded.as_mut()).is_pending(),
                "ping={ping}: newly enqueued reliable still has its full budget"
            );
            tokio::time::advance(budget).await;
            assert!(
                matches!(guarded.await, Err(QueueWriteError::SojournExpired)),
                "ping={ping}: arrival must wake watchdog and cancel the stalled write"
            );
        }
        assert_eq!(rx.len(), 1, "ping={ping}: reliable stays resident");
        assert_eq!(
            close_signal.requested_reason(),
            Some(CloseReason::SlowConsumer)
        );
        tokio::time::resume();
        assert_watchdog_socket_teardown(
            pair,
            &mut rx,
            &player_id,
            &server,
            &close_signal,
            &probe_state,
            pressure_frames,
            if ping { 1 } else { 2 },
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn assert_watchdog_socket_teardown(
    pair: UpgradedSocketPair,
    rx: &mut OutboundReceiver,
    player_id: &PlayerId,
    server: &Arc<EnhancedGameServer>,
    close_signal: &ConnectionCloseSignal,
    probe_state: &lite_watch::Sender<PingProbeState>,
    pressure_frames: usize,
    expected_abandoned: u64,
) {
    let UpgradedSocketPair {
        mut server_sink,
        mut client,
        serve_task,
        ..
    } = pair;
    let drain = tokio::spawn(async move {
        let mut binary_lengths = Vec::new();
        let mut data_frames = 0;
        let mut close_code = None;
        while let Some(frame) = client.next().await {
            match frame.expect("recovered socket stream stays decodable") {
                TungsteniteMessage::Binary(bytes) => {
                    assert!(
                        bytes.iter().all(|byte| *byte == 0),
                        "pressure frame payload stays intact"
                    );
                    binary_lengths.push(bytes.len());
                }
                TungsteniteMessage::Text(text) => {
                    let message: ServerMessage = serde_json::from_str(&text)
                        .expect("recovered text frame remains valid JSON");
                    if matches!(message, ServerMessage::GameData { .. }) {
                        data_frames += 1;
                    }
                }
                TungsteniteMessage::Close(close) => {
                    close_code = Some(close.expect("semantic close code").code);
                    break;
                }
                _ => {}
            }
        }
        (binary_lengths, data_frames, close_code)
    });
    let mut batcher = MessageBatcher::new(4, 1);
    finalize_closed_connection(
        &mut server_sink,
        rx,
        &mut batcher,
        Some(CloseReason::SlowConsumer),
        player_id,
        server,
        close_signal,
        probe_state,
        Duration::from_secs(5),
    )
    .await;
    let observed = tokio::time::timeout(Duration::from_secs(10), drain)
        .await
        .expect("recovered client finishes close handshake")
        .expect("recovered drain task succeeds");
    serve_task.abort();
    let _ = serve_task.await;
    assert_eq!(
        observed.0,
        vec![8 << 20; pressure_frames],
        "each pressure frame reaches the client whole exactly once"
    );
    assert_eq!(
        observed.1, 0,
        "expired reliable backlog must never reach the client"
    );
    assert_eq!(
        observed.2,
        Some(4002.into()),
        "watchdog emits slow-consumer close"
    );
    assert_eq!(
        server
            .metrics()
            .websocket_messages_dropped
            .load(Ordering::Relaxed),
        expected_abandoned,
        "teardown counts each abandoned queued or selected frame exactly once"
    );
    assert_eq!(
        server
            .metrics()
            .delivery_metrics_by_class()
            .reliable
            .abandoned,
        1,
        "resident reliable frame is abandoned exactly once"
    );
    assert_eq!(
        server
            .metrics()
            .websocket_slow_consumer_disconnects
            .load(Ordering::Relaxed),
        1,
        "watchdog records one disconnect"
    );
}

/// Issue #396 sweep pin: on a v3 connection the writer re-checks the
/// control lane before every data write, so a queued control message
/// bypasses a staged data batch instead of trailing it
/// (`OutboundReceiver::try_recv_control` documents the bypass). The data
/// batch itself keeps its FIFO order.
///
/// The queue-level pins cover `try_recv_control` in isolation; this pins
/// the writer-level interleave on a real socket, because that drain loop
/// is exactly the code a batching refactor could silently flatten into
/// "flush the batch first, controls after". Pre-v3 connections keep
/// strict legacy-lane FIFO by design, so this negotiates v3.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn send_batch_control_bypasses_the_data_batch_mid_drain() {
    let server = test_server().await;
    let player_id = PlayerId::from_u128(9);
    let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
    tx.set_protocol_version(3);
    for seq in 1..=2 {
        tx.try_enqueue_data(ledger_data(seq))
            .unwrap_or_else(|_| panic!("queue seq {seq}"));
    }
    // Stage the data batch the way the live writer loop does: popped from
    // the queue, held by the batcher between writes.
    let mut batcher = MessageBatcher::new(1, 1);
    for _ in 0..2 {
        let queued = rx
            .recv()
            .await
            .expect("data item available")
            .expect("receiver open");
        assert_eq!(
            queued.class(),
            Some(crate::protocol::DeliveryClass::Reliable)
        );
        batcher.queue(queued);
    }
    tx.try_enqueue_control(Arc::new(ServerMessage::Error {
        message: "control bypasses the batch".into(),
        error_code: None,
    }))
    .expect("control lane has capacity");

    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let mut pair = UpgradedSocketPair::connect().await;
    send_batch(
        &mut pair.server_sink,
        &mut batcher,
        &mut rx,
        &player_id,
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(5),
        WritePhase::Live,
    )
    .await
    .expect("batch drains cleanly");

    let mut observed = Vec::new();
    for _ in 0..3 {
        let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "frame arrives; observed={observed:?} rx_len={} batcher_len={}",
                    rx.len(),
                    batcher.len()
                )
            })
            .expect("client stream healthy")
            .expect("frame decodes");
        match frame {
            TungsteniteMessage::Text(text) => {
                let message: ServerMessage = serde_json::from_str(&text)
                    .unwrap_or_else(|error| panic!("decode {text}: {error}"));
                match message {
                    ServerMessage::GameData { data, .. } => observed.push(format!(
                        "data:{}",
                        data.get("n")
                            .and_then(serde_json::Value::as_u64)
                            .expect("frame carries its n")
                    )),
                    ServerMessage::Error { .. } => observed.push("control".to_string()),
                    other => panic!("unexpected frame {other:?}"),
                }
            }
            other => panic!("unexpected ws frame {other:?}"),
        }
    }
    assert_eq!(
        observed,
        vec!["control", "data:1", "data:2"],
        "the queued control precedes the staged data batch; the batch stays FIFO"
    );
    pair.shutdown().await;
}

/// Issue #396 sweep pin: teardown abandonment accounting covers the batcher
/// and the queue together, per delivery class, and class-less control
/// traffic stays out of the per-class ledger.
///
/// Every finalize test stages an empty batcher, so a refactor that dropped
/// `batcher.len()`/`batcher.count_by_class()` from
/// `record_abandoned_by_class` (or folded control traffic into a class)
/// would pass the whole suite. This pins the per-class ledger directly
/// with a non-empty batcher and a queued control.
#[tokio::test]
async fn record_abandoned_by_class_covers_batcher_and_excludes_control() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let (tx, mut rx) =
        crate::coordination::outbound_queue::channel_with_metrics(16, 16, Arc::clone(&metrics));
    tx.set_protocol_version(3);
    let reliable =
        |seq: u64| class_ledger_data(seq, crate::protocol::DeliveryClass::Reliable, None);
    let latest = |seq: u64, key: u32| {
        class_ledger_data(seq, crate::protocol::DeliveryClass::Latest, Some(key))
    };
    let volatile =
        |seq: u64| class_ledger_data(seq, crate::protocol::DeliveryClass::Volatile, None);
    // Queue holds [reliable, latest, volatile, reliable, latest]; the
    // batcher will stage the first two pops [reliable, latest]. The
    // control stays queued and must appear in no per-class ledger.
    tx.try_enqueue_data(reliable(1)).expect("queue reliable");
    tx.try_enqueue_data(latest(2, 20)).expect("queue latest");
    tx.try_enqueue_data(volatile(3)).expect("queue volatile");
    tx.try_enqueue_data(reliable(4)).expect("queue reliable");
    tx.try_enqueue_data(latest(5, 50)).expect("queue latest");
    let mut batcher = MessageBatcher::new(1, 1);
    for expected_class in [
        crate::protocol::DeliveryClass::Reliable,
        crate::protocol::DeliveryClass::Latest,
    ] {
        let queued = rx
            .recv()
            .await
            .expect("data item available")
            .expect("receiver open");
        assert_eq!(queued.class(), Some(expected_class));
        batcher.queue(queued);
    }
    tx.try_enqueue_control(Arc::new(ServerMessage::Error {
        message: "class-less control".into(),
        error_code: None,
    }))
    .expect("control lane has capacity");
    super::record_abandoned_by_class(&rx, &batcher);

    let by_class = metrics.delivery_metrics_by_class();
    assert_eq!(by_class.reliable.abandoned, 2, "one batched, one queued");
    assert_eq!(by_class.latest.abandoned, 2, "one batched, one queued");
    assert_eq!(by_class.volatile.abandoned, 1, "queued only");
    assert_eq!(batcher.len(), 2, "accounting never drains the batcher");
    assert_eq!(
        rx.len(),
        4,
        "three data items plus the class-less control stay queued"
    );
}

/// The server→client messages documented as v3-only must fail closed on a
/// pre-v3 wire.
///
/// `Signal`, `NewPeer`, `SessionPlan`, `PeerTransportStatus`, `RelayStats`,
/// `GoingAway`, and `DeliveryReport`, plus the capability-gated
/// `RoomOperationResult`, exist only on the protocol-v3 wire
/// (`docs/protocol.md` "New v3 messages"). Every emission site checks the
/// recipient's negotiated version before enqueueing, but routing and a
/// reconnect identity swap can race that check (issue #463): the writer is
/// the last serialization point that owns the recipient's version, so it
/// suppresses these variants exactly where the per-recipient GameData
/// stamp projection already lives — accounted, never fenced, never on the
/// wire of a connection that cannot parse them.
///
/// The no-leak half uses frame order, not a timed wait: `send_queued`
/// makes the suppress-or-write decision before it returns, so a close
/// frame enqueued afterwards sits at the end of the single ordered TCP
/// stream. The client observing that close (or clean EOF) as its FIRST
/// event proves nothing was written ahead of it — the same oracle a
/// fixed 500 ms negative-wait approximated, minus the 8 × 500 ms of
/// real sleeping that set this test's multi-second floor (and any leak
/// slower than the wait window was invisible to it).
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn v3_only_messages_fail_closed_on_a_pre_v3_wire() {
    use crate::protocol::{
        RoomOperationId, RoomOperationResult, SessionGeneration, SessionPlanPayload, Topology,
        Transport,
    };

    let v3_only_messages: Vec<(&'static str, ServerMessage)> = vec![
        (
            "Signal",
            ServerMessage::Signal {
                from: PlayerId::from_u128(4),
                generation: SessionGeneration::from_u128(1),
                signal: serde_json::json!({ "offer": {} }),
            },
        ),
        (
            "NewPeer",
            ServerMessage::NewPeer {
                peer_id: PlayerId::from_u128(4),
                you_initiate: true,
            },
        ),
        (
            "SessionPlan",
            ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
                generation: SessionGeneration::from_u128(1),
                topology: Topology::Relay,
                transport: Transport::Relay,
                host: None,
                direct_endpoint: None,
                peers: Vec::new(),
                ice_servers: Vec::new(),
                fallback: Transport::Relay,
                addressed_binary_peers: None,
            })),
        ),
        (
            "PeerTransportStatus",
            ServerMessage::PeerTransportStatus {
                peer_id: PlayerId::from_u128(4),
                transport: Transport::WebRtc,
                connected: true,
            },
        ),
        (
            "RelayStats",
            ServerMessage::RelayStats {
                interval_ms: 1_000,
                sent_to_you: 1,
                dropped_for_you: 0,
                backpressure_events: 0,
            },
        ),
        (
            "GoingAway",
            ServerMessage::GoingAway {
                deadline_ms: 1,
                retry_after_secs: None,
            },
        ),
        (
            "DeliveryReport",
            ServerMessage::DeliveryReport(Box::default()),
        ),
        (
            "RoomOperationResult",
            ServerMessage::RoomOperationResult {
                operation_id: RoomOperationId::from_u128(1),
                result: Box::new(RoomOperationResult::RoomLeft),
            },
        ),
    ];

    for (name, message) in v3_only_messages {
        for (recipient_is_v3, context) in [
            (false, "{name}: pre-v3 queue must suppress the frame"),
            (true, "{name}: v3 queue must still deliver the frame"),
        ] {
            let context = context.replace("{name}", name);
            let server = test_server().await;
            let player_id = PlayerId::from_u128(9);
            let (tx, rx) = crate::coordination::outbound_queue::channel(4, 4);
            if recipient_is_v3 {
                tx.set_protocol_version(3);
            }

            let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
            let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
            let mut pair = UpgradedSocketPair::connect().await;

            let queued = Arc::new(message.clone());
            send_queued(
                &mut pair.server_sink,
                crate::coordination::outbound_queue::QueuedOutbound::test_control(Arc::clone(
                    &queued,
                )),
                None,
                &rx,
                &player_id,
                &server,
                &close_signal,
                &probe_state,
                Duration::ZERO,
                WritePhase::Live,
            )
            .await
            .unwrap_or_else(|error| {
                panic!("{context}: the suppression must never fail the writer: {error:?}")
            });

            if recipient_is_v3 {
                let frame = tokio::time::timeout(Duration::from_secs(10), pair.client.next())
                    .await
                    .unwrap_or_else(|_elapsed| {
                        panic!("{context}: frame write completed before this read")
                    })
                    .expect("client frame");
                match frame.expect("client frame") {
                    TungsteniteMessage::Text(text) => {
                        let decoded: ServerMessage = serde_json::from_str(&text)
                            .unwrap_or_else(|error| panic!("{context}: decode {text}: {error}"));
                        assert_eq!(
                            std::mem::discriminant(&decoded),
                            std::mem::discriminant(queued.as_ref()),
                            "{context}: the delivered variant must be the queued one"
                        );
                    }
                    other => panic!("{context}: expected a text frame, got {other:?}"),
                }
            } else {
                pair.server_sink
                    .send(Message::Close(None))
                    .await
                    .unwrap_or_else(|error| {
                        panic!("{context}: close after the suppression decision: {error:?}")
                    });
                let terminal =
                    tokio::time::timeout(Duration::from_secs(10), pair.client.next()).await;
                match terminal {
                    Err(_elapsed) => panic!(
                        "{context}: the enqueued close never reached the client; \
                             the suppression path must not stall the wire"
                    ),
                    Ok(None) => {}
                    Ok(Some(Ok(TungsteniteMessage::Close(_)))) => {}
                    Ok(Some(other)) => {
                        panic!("{context}: unexpected client event ahead of the close: {other:?}")
                    }
                }
                assert!(
                    !rx.abandoned_in_flight_write(),
                    "{context}: a known-rejected-before-write frame must never fence the queue"
                );
                assert_eq!(
                    server
                        .metrics()
                        .websocket_messages_dropped
                        .load(Ordering::Relaxed),
                    1,
                    "{context}: the suppressed frame must be accounted, not lost silently"
                );
            }
            pair.shutdown().await;
        }
    }
}

/// A 1009 teardown must flush coalesced unsupported-format omission
/// reports like every other finalize branch.
///
/// A queued `DeliveryReport` carrier pops with its post-write flush still
/// ahead of it (`flush_before` is deliberately false for carriers), so an
/// oversized carrier's own TooLarge failure lands in the
/// `OutboundMessageTooLarge` finalize branch with writable coalesced
/// omissions still pending. The recipient already observed those frames
/// being skipped; letting them die silently leaves them unreported even
/// though the socket remained writable, contradicting the documented
/// close-flush promise ("a closing connection flushes them too").
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn too_large_close_still_flushes_coalesced_omission_reports() {
    let server = test_server().await;
    let player_id = PlayerId::from_u128(9);
    let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
    tx.set_protocol_version(3);
    let omitted = |seq| crate::coordination::outbound_queue::DataDeliveryMetadata {
        class: crate::protocol::DeliveryClass::Volatile,
        key: None,
        from_player: PlayerId::from_u128(4),
        room_id: crate::protocol::RoomId::from_u128(11),
        epoch: 1,
        seq,
    };
    assert!(rx.record_unsupported_format(omitted(7)));
    assert!(rx.record_unsupported_format(omitted(8)));
    assert!(
        rx.pending_unsupported_report().is_some(),
        "precondition: coalesced omissions must be pending before teardown"
    );

    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let mut pair = UpgradedSocketPair::connect().await;
    let mut batcher = MessageBatcher::new(1, 1);
    finalize_closed_connection(
        &mut pair.server_sink,
        &mut rx,
        &mut batcher,
        Some(CloseReason::OutboundMessageTooLarge),
        &player_id,
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(5),
    )
    .await;

    // The oracle is the bytes the client received: the omission report
    // must reach the writable socket BEFORE the coded close frame.
    let (reports, close_frame) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut reports = Vec::new();
        let mut close_frame = None;
        while let Some(frame) = pair.client.next().await {
            match frame.expect("client frame") {
                TungsteniteMessage::Text(text) => {
                    if matches!(
                        serde_json::from_str::<ServerMessage>(&text),
                        Ok(ServerMessage::DeliveryReport(_))
                    ) {
                        reports.push(text);
                    }
                }
                TungsteniteMessage::Close(close) => {
                    close_frame = Some(close.expect("the semantic close frame carries its code"));
                    break;
                }
                _other_frame => continue,
            }
        }
        (reports, close_frame)
    })
    .await
    .expect("server never closed the upgraded socket");
    assert_eq!(
        reports.len(),
        1,
        "the coalesced omission report must be flushed exactly once on a 1009 close"
    );
    let report: ServerMessage = serde_json::from_str(&reports[0]).expect("flushed report decodes");
    let ServerMessage::DeliveryReport(report) = report else {
        panic!("only a DeliveryReport was collected");
    };
    assert_eq!(report.gaps.len(), 1, "contiguous omissions stay one range");
    let gap = &report.gaps[0];
    assert_eq!(gap.from_player, PlayerId::from_u128(4));
    assert_eq!((gap.from_seq, gap.to_seq), (7, 8));
    assert_eq!(
        gap.reason,
        crate::protocol::DeliveryGapReason::UnsupportedFormat,
        "the flushed ranges must be exactly the omissions seeded before teardown"
    );
    let close_frame = close_frame.expect("the teardown ends in its coded close frame");
    assert_eq!(
        close_frame.code,
        1009.into(),
        "the oversized-message close code is unchanged by the flush"
    );
    assert!(
        rx.pending_unsupported_report().is_none(),
        "a flushed report must be retired from pending accounting"
    );
    drop(tx);
    pair.shutdown().await;
}

/// The one write path that bypasses the fail-closed v3-only arm
/// (`write_pending_unsupported_report`) must itself fail closed on a
/// pre-v3 queue.
///
/// A pre-v3 queue can never accumulate a pending unsupported-format
/// report: accumulation is v3-gated at record time, and no `Authenticate`
/// is ever processed after any other client message has been seen (later
/// attempts are refused, or the connection is closed outright in allowlist
/// mode), while omissions require room data flow. This pin simulates that
/// invariant being violated anyway and requires the write path to fail
/// closed: the v3-only frame never reaches the pre-v3 wire, and the
/// unwritable ranges stay pending (ranges retire only after the wire,
/// never before).
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn pending_omission_report_fails_closed_on_a_pre_v3_wire() {
    let server = test_server().await;
    let player_id = PlayerId::from_u128(9);
    let (tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
    tx.set_protocol_version(3);
    let omitted = |seq| crate::coordination::outbound_queue::DataDeliveryMetadata {
        class: crate::protocol::DeliveryClass::Volatile,
        key: None,
        from_player: PlayerId::from_u128(4),
        room_id: crate::protocol::RoomId::from_u128(11),
        epoch: 1,
        seq,
    };
    assert!(rx.record_unsupported_format(omitted(7)));
    assert!(
        rx.pending_unsupported_report().is_some(),
        "precondition: the omission must be pending before teardown"
    );
    // The only way a pre-v3 queue could hold a pending report: a version
    // regression after v3 accumulation. Unreachable in production; that is
    // exactly why the write path may only fail closed.
    tx.set_protocol_version(2);

    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let mut pair = UpgradedSocketPair::connect().await;
    let mut batcher = MessageBatcher::new(1, 1);
    finalize_closed_connection(
        &mut pair.server_sink,
        &mut rx,
        &mut batcher,
        Some(CloseReason::OutboundMessageTooLarge),
        &player_id,
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(5),
    )
    .await;

    // The oracle is the bytes the client received: no DeliveryReport may
    // appear on the pre-v3 wire, and the coded close still completes.
    let (reports, close_frame) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut reports = Vec::new();
        let mut close_frame = None;
        while let Some(frame) = pair.client.next().await {
            match frame.expect("client frame") {
                TungsteniteMessage::Text(text) => {
                    if matches!(
                        serde_json::from_str::<ServerMessage>(&text),
                        Ok(ServerMessage::DeliveryReport(_))
                    ) {
                        reports.push(text);
                    }
                }
                TungsteniteMessage::Close(close) => {
                    close_frame = Some(close.expect("the semantic close frame carries its code"));
                    break;
                }
                _other_frame => continue,
            }
        }
        (reports, close_frame)
    })
    .await
    .expect("server never closed the upgraded socket");
    assert!(
        reports.is_empty(),
        "a v3-only omission report must be fail-closed on a pre-v3 wire"
    );
    let close_frame = close_frame.expect("the teardown ends in its coded close frame");
    assert_eq!(
        close_frame.code,
        1009.into(),
        "the fail-closed bypass must not disturb the teardown close code"
    );
    assert!(
        rx.pending_unsupported_report().is_some(),
        "unwritten ranges stay pending: they retire only after the wire"
    );
    drop(tx);
    pair.shutdown().await;
}

/// Issue #415: teardown after an abandoned in-flight write must never hand
/// the client a corrupt byte stream.
///
/// A large binary frame's write is cancelled mid-flight on a real upgraded
/// socket (the client clamps its receive buffer tiny and never reads, so
/// on backpressure-applying platforms part of the frame stays unflushed),
/// the queue is fenced
/// exactly as
/// `SendAccounting::drop` does in production, and then the slow-consumer
/// teardown — farewell Error plus coded close — writes onto the same sink.
/// The client must observe the abandoned frame COMPLETE (never truncated),
/// every later frame on a clean frame boundary, and a decodable stream all
/// the way through the close handshake.
/// Client-side SO_RCVBUF clamp used to make kernel buffering (and hence a
/// cancelled-mid-flush write) deterministic across platforms.
const CLIENT_CLAMPED_RECV_BUFFER_BYTES: u32 = 4 << 10;

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn teardown_behind_an_abandoned_write_still_delivers_a_clean_stream() {
    const PAYLOAD_BYTES: usize = 8 << 20;
    let server = test_server().await;
    let player_id = PlayerId::from_u128(9);
    let (_tx, mut rx) = crate::coordination::outbound_queue::channel(16, 16);
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());

    // The client clamps SO_RCVBUF tiny before connecting and then never
    // reads, so the server's socket buffers saturate inside the very first
    // flush on every supported OS and the huge frame cannot complete.
    let mut pair = UpgradedSocketPair::connect_with_small_client_recv_buffer(Some(
        CLIENT_CLAMPED_RECV_BUFFER_BYTES,
    ))
    .await;

    // Drive one flush poll, then cancel the write exactly as the close
    // select cancels the live loop: wherever the cancellation lands (part
    // of the frame still unflushed on kernels that apply backpressure,
    // fully accepted into buffers elsewhere), the wire position is unknown
    // to the accounting layer — which is precisely the state teardown must
    // handle cleanly.
    let send = pair
        .server_sink
        .send(axum::extract::ws::Message::Binary(axum::body::Bytes::from(
            vec![0xAB_u8; PAYLOAD_BYTES],
        )));
    tokio::pin!(send);
    let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
    let _polled = send.as_mut().poll(&mut context);
    // Dropping the pinned send future cancels it mid-flight.
    let _cancelled = send;

    // The production fence: a socket write owned one payload and its
    // future was dropped before resolving.
    let accounting = crate::websocket::sending::SendAccounting::new(
        &rx,
        &server,
        &probe_state,
        player_id,
        Some(crate::protocol::DeliveryClass::Reliable),
    );
    drop(accounting);
    assert!(
        rx.abandoned_in_flight_write(),
        "the dropped write must fence the connection"
    );

    // Split the pair so the client half drains concurrently while the
    // server half runs teardown: the bounded farewell writes need an
    // active reader to make progress, exactly like production.
    let UpgradedSocketPair {
        mut server_sink,
        mut client,
        serve_task,
        ..
    } = pair;
    let drain = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(frame) = client.next().await {
            match frame.expect("client stream must stay decodable") {
                TungsteniteMessage::Close(_) => break,
                other => frames.push(other),
            }
        }
        frames
    });

    let (close_signal, _close_listener) = ConnectionCloseSignal::channel();
    let mut batcher = MessageBatcher::new(1, 1);
    finalize_closed_connection(
        &mut server_sink,
        &mut rx,
        &mut batcher,
        Some(CloseReason::SlowConsumer),
        &player_id,
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(5),
    )
    .await;

    let frames = tokio::time::timeout(Duration::from_secs(10), drain)
        .await
        .expect("client drain must finish in time")
        .expect("client drain task must not panic");
    serve_task.abort();
    let _ = serve_task.await;

    // The abandoned frame must arrive whole: tungstenite retains any
    // unflushed tail inside the sink, so appended teardown bytes continue
    // behind it instead of truncating it.
    assert!(
        matches!(
            frames.first(),
            Some(TungsteniteMessage::Binary(data)) if data.len() == PAYLOAD_BYTES
        ),
        "first client frame must be the complete abandoned binary payload, got {:?}",
        frames.first().map(|frame| match frame {
            TungsteniteMessage::Binary(data) => format!("binary len {}", data.len()),
            other => format!("other {other:?}"),
        })
    );
    // The farewell Error frame must follow on a clean boundary...
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame, TungsteniteMessage::Text(_))),
        "the slow-consumer farewell must reach the client"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore)]
async fn oversized_message_discovered_during_normal_close_flush_promotes_close_to_1009() {
    let server = test_server_with_config(ServerConfig {
        max_message_size: 256,
        max_signal_bytes: 256,
        max_outbound_message_size: 1024,
        max_connection_info_bytes: 3,
        ..ServerConfig::default()
    })
    .await;
    let player_id = PlayerId::from_u128(9);
    let (tx, mut rx) = crate::coordination::outbound_queue::channel(4, 4);
    let from_player = PlayerId::from_u128(10);
    tx.try_enqueue_data(crate::coordination::outbound_queue::OutboundData::new(
        Arc::new(ServerMessage::GameData {
            from_player,
            data: serde_json::json!({"blob": "x".repeat(2048)}),
            seq: Some(1),
            epoch: Some(1),
            class: Some(crate::protocol::DeliveryClass::Reliable),
            key: None,
            sender_index: None,
        }),
        crate::coordination::outbound_queue::DataDeliveryMetadata {
            class: crate::protocol::DeliveryClass::Reliable,
            key: None,
            from_player,
            room_id: crate::protocol::RoomId::from_u128(11),
            epoch: 1,
            seq: 1,
        },
    ))
    .expect("enqueue oversized close-flush message");
    drop(tx);

    let (close_signal, _listener) = ConnectionCloseSignal::channel();
    let (probe_state, _probe_updates) = lite_watch::channel(PingProbeState::default());
    let mut pair = UpgradedSocketPair::connect().await;
    let mut batcher = MessageBatcher::new(1, 1);
    finalize_closed_connection(
        &mut pair.server_sink,
        &mut rx,
        &mut batcher,
        None,
        &player_id,
        &server,
        &close_signal,
        &probe_state,
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        pair.read_exact_close().await,
        (1009, "outbound_message_too_large".to_string())
    );
    assert_eq!(
        server
            .metrics()
            .websocket_messages_dropped
            .load(Ordering::Relaxed),
        1,
        "the rejected queued item must be counted exactly once"
    );
    pair.shutdown().await;
}
