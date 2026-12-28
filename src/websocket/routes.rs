use crate::database::DatabaseConfig;
use crate::security::{OriginPolicy, OriginPolicyError};
use crate::server::{EnhancedGameServer, ServerConfig};
use axum::extract::{Extension, State};
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use serde::Serialize;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpSocket, TcpStream};

#[cfg(not(feature = "tls"))]
use super::handler::{websocket_handler, websocket_handler_v3};
#[cfg(feature = "tls")]
use super::handler::{
    websocket_handler_v3_with_verified_certificate as websocket_handler_v3,
    websocket_handler_with_verified_certificate as websocket_handler,
};
use super::metrics::{
    metrics_handler, prometheus_metrics_handler, room_lookup_handler, sessions_metrics_handler,
};

const LISTENER_BACKLOG: u32 = 1_024;

/// HTTP/2 keep-alive PING interval for the serve stacks (issue #553).
///
/// hyper arms the HTTP/1 header-read deadline but exposes no header deadline
/// for HTTP/2: a direct-TCP client that sends the h2 preface plus SETTINGS and
/// then parks otherwise holds an fd, a task, and buffers forever. The
/// keep-alive cycle reaps such connections: a PING every
/// [`H2_KEEP_ALIVE_INTERVAL`], and the connection is closed when no PING
/// acknowledgement arrives within [`H2_KEEP_ALIVE_TIMEOUT`]. A client that
/// answers PINGs still holds its connection, so an h2-terminating reverse
/// proxy with its own idle timeout remains the stronger mitigation for
/// direct-TCP deployments (see the deployment guide).
pub const H2_KEEP_ALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);

/// HTTP/2 keep-alive PING acknowledgement deadline; see
/// [`H2_KEEP_ALIVE_INTERVAL`].
pub const H2_KEEP_ALIVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Explicit HTTP timeouts for the plain-TCP serve path.
///
/// Production construction arms the configured header-read deadline (issue
/// #518) and the shared HTTP/2 keep-alive pair (issue #553); tests may build
/// one with tighter values to observe the same semantics quickly.
#[derive(Clone, Copy, Debug)]
pub struct HttpServeTimeouts {
    /// HTTP/1.1 pre-upgrade header-read deadline.
    pub header_read_timeout: std::time::Duration,
    /// HTTP/2 keep-alive PING interval; see [`H2_KEEP_ALIVE_INTERVAL`].
    pub h2_keep_alive_interval: std::time::Duration,
    /// HTTP/2 keep-alive PING acknowledgement deadline; see
    /// [`H2_KEEP_ALIVE_TIMEOUT`].
    pub h2_keep_alive_timeout: std::time::Duration,
}

impl HttpServeTimeouts {
    /// Production timeouts: the operator-configured header-read deadline plus
    /// the shared HTTP/2 keep-alive constants.
    pub fn production(header_read_timeout: std::time::Duration) -> Self {
        Self {
            header_read_timeout,
            h2_keep_alive_interval: H2_KEEP_ALIVE_INTERVAL,
            h2_keep_alive_timeout: H2_KEEP_ALIVE_TIMEOUT,
        }
    }
}

/// Bind a TCP listener whose accepted sockets inherit a bounded send buffer.
///
/// A bounded kernel handoff is part of the WebSocket control-priority
/// contract: once a data frame has been accepted by TCP, application-level
/// queue priority cannot move a later Ping or delivery report ahead of it.
pub fn bind_tcp_listener(
    addr: SocketAddr,
    socket_send_buffer_bytes: u32,
) -> std::io::Result<TcpListener> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    if socket_send_buffer_bytes > 0 {
        socket.set_send_buffer_size(socket_send_buffer_bytes)?;
    }
    let effective_send_buffer_bytes = socket.send_buffer_size()?;
    socket.bind(addr)?;
    let listener = socket.listen(LISTENER_BACKLOG)?;
    tracing::info!(
        requested_send_buffer_bytes = socket_send_buffer_bytes,
        effective_send_buffer_bytes,
        "Bound TCP listener with bounded WebSocket kernel handoff"
    );
    Ok(listener)
}

/// Disable Nagle's algorithm on an accepted connection so small,
/// latency-sensitive relay frames are flushed immediately instead of being held
/// by the Nagle × delayed-ACK interaction (~40-90 ms on loopback).
///
/// `TCP_NODELAY` is a per-connection option and is **not** reliably inherited
/// from the listening socket on Linux, so it must be applied to every accepted
/// stream rather than once in [`bind_tcp_listener`]. This is the single place
/// that configures an accepted socket: the plain `axum::serve` path reaches it
/// through [`bind_serve_listener`] (`tap_io`) and the TLS path through
/// [`ConfiguredAcceptor`], so both stacks share identical semantics. A socket
/// that refuses `TCP_NODELAY` is still served — we warn rather than drop it. See
/// the "accepted sockets set TCP_NODELAY" Architectural Invariant in `.llm/`.
pub(crate) fn configure_accepted_socket(stream: &TcpStream) {
    if let Err(err) = stream.set_nodelay(true) {
        tracing::warn!(%err, "failed to set TCP_NODELAY on accepted socket");
    }
}

/// Bind a plain-TCP listener whose accepted sockets are configured for
/// low-latency relay: a bounded send buffer (via [`bind_tcp_listener`]) plus
/// `TCP_NODELAY` (via the crate-internal `configure_accepted_socket`).
///
/// `bind_serve_listener` (this fn) remains the single seam for plain
/// `axum::serve` consumers; the production server, `run_server`, and the
/// integration-test harness instead use
/// [`serve_with_http_header_deadline`], which applies the identical
/// `configure_accepted_socket` per accepted stream — so every path shares
/// accepted-socket semantics and a regression in the nodelay wiring fails
/// tests instead of silently shipping (issue #197).
pub fn bind_serve_listener(
    addr: SocketAddr,
    socket_send_buffer_bytes: u32,
) -> std::io::Result<axum::serve::TapIo<TcpListener, fn(&mut TcpStream)>> {
    Ok(bind_tcp_listener(addr, socket_send_buffer_bytes)?
        .tap_io(configure_accepted_socket_io as fn(&mut TcpStream)))
}

/// `tap_io` adapter for [`configure_accepted_socket`]: `tap_io` hands a
/// `&mut TcpStream`, and using a named `fn` (rather than a closure) keeps the
/// returned listener type nameable so [`bind_serve_listener`] can hand back a
/// concrete `TapIo`.
fn configure_accepted_socket_io(stream: &mut TcpStream) {
    configure_accepted_socket(stream);
}

use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
// `IntoMakeServiceWithConnectInfo` implements `tower_service::Service<SocketAddr>`
// through axum's `Connected<SocketAddr>` impl: calling it per accepted
// connection reproduces exactly what axum::serve does internally.
use tower_service::Service;

/// Serve the plain-TCP path with explicitly armed HTTP deadlines.
///
/// `axum::serve` leaves hyper's `Timer` unset, which silently disables
/// hyper's own (30-second) header-read timeout: a raw-HTTP client can park a
/// partial request forever before any application handler or WebSocket
/// deadline sees it (issue #518). HTTP/2 has no header deadline at all, so
/// this path also arms the h2 keep-alive cycle to reap parked h2 connections
/// (issue #553). This path drives the same hyper-util auto builder axum
/// drives, but arms `timer` + `header_read_timeout` + h2 keep-alive, applies
/// the same accepted-socket configuration as [`bind_serve_listener`],
/// keeps HTTP/2 CONNECT so WebSocket-over-HTTP/2 keeps working, and releases
/// the listening socket before waiting for accepted connections to finish.
pub async fn serve_with_http_header_deadline(
    listener: TcpListener,
    mut make_service: axum::extract::connect_info::IntoMakeServiceWithConnectInfo<
        axum::Router,
        SocketAddr,
    >,
    timeouts: HttpServeTimeouts,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    /// Resolves once the shared shutdown watch flips (or its sender drops) —
    /// the same trigger semantics axum's graceful-shutdown future uses.
    async fn shutdown_resolved(mut rx: tokio::sync::watch::Receiver<bool>) {
        loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    let shutdown = shutdown_resolved(shutdown_rx);
    tokio::pin!(shutdown);
    let (connection_shutdown_tx, connection_shutdown_rx) = tokio::sync::watch::channel(false);

    // Track every in-flight connection task so the serve future — like axum's
    // graceful shutdown — waits for them after the accept loop stops.
    let mut connections = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                // Retry semantics copied from axum's Listener impl: transient
                // connection errors are shed silently, anything else (e.g.
                // EMFILE under hostile traffic) logs at error level, sleeps
                // one second, and retries instead of killing the server.
                let (stream, remote_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        if !is_accept_connection_error(&error) {
                            tracing::error!(%error, "accept error");
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        }
                        continue;
                    }
                };
                configure_accepted_socket(&stream);
                // Reap completed tasks opportunistically: a JoinSet retains
                // every finished task until it is joined, so without this the
                // long-lived server would grow unboundedly with total
                // connections served. Join failures (handler panics) become
                // visible here instead of vanishing into the shutdown drain.
                while let Some(join_result) = connections.try_join_next() {
                    if let Err(join_error) = join_result {
                        tracing::warn!(error = %join_error, "connection task failed");
                    }
                }
                let tower_service = make_service
                    .call(remote_addr)
                    .await
                    .unwrap_or_else(|error| match error {});
                let hyper_service = TowerToHyperService::new(tower_service);
                let connection_shutdown = shutdown_resolved(connection_shutdown_rx.clone());

                // Per-connection builder, mirroring axum::serve. The timer
                // must be set for the header-read timeout to take effect at
                // all — without it hyper's default stays silently inert.
                connections.spawn(async move {
                    let mut builder = auto::Builder::new(TokioExecutor::new());
                    builder
                        .http1()
                        .timer(TokioTimer::new())
                        .header_read_timeout(timeouts.header_read_timeout);
                    // CONNECT protocol needed for HTTP/2 WebSockets (RFC
                    // 8441), matching axum::serve's http2 configuration. The
                    // keep-alive cycle reaps h2 connections parked after the
                    // preface (issue #553), which hyper's h2 path otherwise
                    // holds forever. The h2 builder needs its OWN timer: the
                    // http1 timer is not shared, and keep-alive pings panic
                    // without one (hyper "You must supply a timer").
                    builder
                        .http2()
                        .timer(TokioTimer::new())
                        .enable_connect_protocol()
                        .keep_alive_interval(Some(timeouts.h2_keep_alive_interval))
                        .keep_alive_timeout(timeouts.h2_keep_alive_timeout);

                    tokio::pin!(connection_shutdown);
                    let conn = builder.serve_connection_with_upgrades(
                        TokioIo::new(super::CountingIo::accepted(stream)),
                        hyper_service,
                    );
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = &mut conn => {},
                        _ = &mut connection_shutdown => {
                            // The signal future is complete. Polling it again
                            // panics and drops an active response during drain.
                            conn.as_mut().graceful_shutdown();
                            let _ = conn.await;
                        }
                    }
                });
            }
        }
    }

    // Close the listening socket before accepted connections can announce
    // HTTP shutdown. Those tasks own their established streams separately.
    drop(listener);
    connection_shutdown_tx.send_replace(true);

    // axum's graceful shutdown also WAITS for the in-flight connection tasks
    // after the accept loop stops. Mirror that: the serve
    // future resolves only once every tracked connection has finished, so
    // callers' post-drain bounds remain the true deadline instead of racing
    // detached tasks.
    while connections.join_next().await.is_some() {}
    Ok(())
}

/// Whether an `accept` failure is a transient per-connection error that can be
/// shed and retried immediately (copied from axum's `is_connection_error`).
fn is_accept_connection_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

/// `axum_server` acceptor that applies `configure_accepted_socket` to the raw
/// TCP stream before the TLS handshake, so the TLS serve path shares the exact
/// accepted-socket configuration (and warn-and-continue semantics) of the plain
/// `tap_io` path (issue #197). It wraps the raw stream in [`super::CountingIo`]
/// below TLS, so the socket counters see each socket write (issue #1923).
#[cfg(feature = "tls")]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConfiguredAcceptor;

#[cfg(feature = "tls")]
impl<S> axum_server::accept::Accept<TcpStream, S> for ConfiguredAcceptor {
    type Stream = super::CountingIo<TcpStream>;
    type Service = S;
    type Future = std::future::Ready<std::io::Result<(Self::Stream, S)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        configure_accepted_socket(&stream);
        std::future::ready(Ok((super::CountingIo::accepted(stream), service)))
    }
}

/// Create the nestable Axum router with WebSocket support.
///
/// WebSocket routes accept HTTP/1 GET and HTTP/2 extended CONNECT requests.
///
/// This router is safe to mount under `/v2`: it exposes `/ws`, `/health`, and
/// metrics routes only. The protocol-v3 alias is intentionally added by
/// [`create_standalone_router`] or by the top-level production router so nesting
/// never creates an undocumented `/v2/v3/ws` endpoint.
pub fn create_router(cors_origins: &str) -> axum::Router<Arc<EnhancedGameServer>> {
    create_router_with_origin_policy(parse_origin_policy_or_deny(cors_origins))
}

/// Create the nestable router, returning invalid Origin configuration to the
/// library caller instead of installing the compatibility deny-all policy.
pub fn try_create_router(
    cors_origins: &str,
) -> Result<axum::Router<Arc<EnhancedGameServer>>, OriginPolicyError> {
    OriginPolicy::parse(cors_origins).map(create_router_with_origin_policy)
}

/// Create the nestable router from a policy already validated by the caller.
pub fn create_router_with_origin_policy(
    origin_policy: OriginPolicy,
) -> axum::Router<Arc<EnhancedGameServer>> {
    create_router_inner(origin_policy, false)
}

/// Create a standalone router for library users that serve Signal Fish at the
/// HTTP root rather than nesting [`create_router`] under `/v2`.
/// WebSocket routes accept HTTP/1 GET and HTTP/2 extended CONNECT requests.
pub fn create_standalone_router(cors_origins: &str) -> axum::Router<Arc<EnhancedGameServer>> {
    create_standalone_router_with_origin_policy(parse_origin_policy_or_deny(cors_origins))
}

/// Create the standalone router or return invalid Origin configuration.
pub fn try_create_standalone_router(
    cors_origins: &str,
) -> Result<axum::Router<Arc<EnhancedGameServer>>, OriginPolicyError> {
    OriginPolicy::parse(cors_origins).map(create_standalone_router_with_origin_policy)
}

/// Create the standalone router from a policy already validated by the caller.
pub fn create_standalone_router_with_origin_policy(
    origin_policy: OriginPolicy,
) -> axum::Router<Arc<EnhancedGameServer>> {
    create_router_inner(origin_policy, true)
}

/// Build the top-level `/v3/ws` route with its required Origin policy.
/// The route accepts HTTP/1 GET and HTTP/2 extended CONNECT requests.
pub fn websocket_route_v3(
    cors_origins: &str,
) -> axum::routing::MethodRouter<Arc<EnhancedGameServer>> {
    websocket_route_v3_with_origin_policy(parse_origin_policy_or_deny(cors_origins))
}

/// Build the `/v3/ws` route or return invalid Origin configuration.
pub fn try_websocket_route_v3(
    cors_origins: &str,
) -> Result<axum::routing::MethodRouter<Arc<EnhancedGameServer>>, OriginPolicyError> {
    OriginPolicy::parse(cors_origins).map(websocket_route_v3_with_origin_policy)
}

/// Build the top-level `/v3/ws` route from a pre-validated Origin policy.
/// The route accepts HTTP/1 GET and HTTP/2 extended CONNECT requests.
pub fn websocket_route_v3_with_origin_policy(
    origin_policy: OriginPolicy,
) -> axum::routing::MethodRouter<Arc<EnhancedGameServer>> {
    get(websocket_handler_v3)
        .connect(websocket_handler_v3)
        .layer(Extension(origin_policy))
}

/// Build the version-neutral browser-readable client configuration route.
pub fn client_config_route() -> axum::routing::MethodRouter<Arc<EnhancedGameServer>> {
    get(client_config)
}

/// Build the health-check route so the production topology can serve the
/// real handler at the conventional top-level `/health` path too (the nested
/// router exposes it as `/v2/health`; see `main.rs`).
pub fn health_route() -> axum::routing::MethodRouter<Arc<EnhancedGameServer>> {
    get(health_check)
}

/// Build the readiness-probe route (`/v2/readyz` on the nested router,
/// `/readyz` on the production topology; see `main.rs`).
pub fn readyz_route() -> axum::routing::MethodRouter<Arc<EnhancedGameServer>> {
    get(readyz)
}

fn create_router_inner(
    origin_policy: OriginPolicy,
    include_v3_alias: bool,
) -> axum::Router<Arc<EnhancedGameServer>> {
    use tower_http::trace::TraceLayer;

    let cors = origin_policy.cors_layer();

    let router = axum::Router::new()
        .route("/ws", get(websocket_handler).connect(websocket_handler))
        .route("/client-config", client_config_route())
        .route("/health", get(health_check))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics_handler))
        .route("/metrics/prom", get(prometheus_metrics_handler))
        .route("/metrics/sessions", get(sessions_metrics_handler))
        .route("/metrics/rooms/lookup", get(room_lookup_handler));

    let router = if include_v3_alias {
        router
            .route(
                "/v3/ws",
                get(websocket_handler_v3).connect(websocket_handler_v3),
            )
            .route("/v3/client-config", client_config_route())
    } else {
        router
    };

    router
        .layer(Extension(origin_policy))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
}

#[derive(Debug, Serialize)]
struct ClientConfigResponse {
    max_outbound_message_size: usize,
}

/// Browser-readable pre-connect metadata shared by every protocol version.
async fn client_config(State(server): State<Arc<EnhancedGameServer>>) -> Response {
    (
        [(CACHE_CONTROL, "no-store")],
        Json(ClientConfigResponse {
            max_outbound_message_size: server.config().max_outbound_message_size,
        }),
    )
        .into_response()
}

fn parse_origin_policy_or_deny(cors_origins: &str) -> OriginPolicy {
    OriginPolicy::parse(cors_origins).unwrap_or_else(|error| {
        tracing::error!(%error, "invalid Origin policy; rejecting all WebSocket upgrades");
        OriginPolicy::deny_all_upgrades()
    })
}

/// Health check endpoint
async fn health_check(
    State(server): State<Arc<EnhancedGameServer>>,
) -> axum::response::Result<&'static str> {
    if server.health_check().await {
        Ok("OK")
    } else {
        Err(axum::http::StatusCode::SERVICE_UNAVAILABLE.into())
    }
}

/// Readiness probe (issue #521): 200 until the shutdown drain begins, 503
/// once it has.
///
/// Deliberately distinct from [`health_check`], which stays liveness-only:
/// the in-memory database is healthy while the process refuses new work, so
/// an orchestrator probing liveness would keep routing new connections to a
/// draining instance. A readiness probe flips to 503 at the moment
/// `begin_shutdown_drain` commits — before the `GoingAway` fan-out and the
/// coded `4000` closes — so the deploy tooling can remove the instance from
/// the load balancer while clients still receive their graceful close. The
/// verdict varies over time, so the response is `Cache-Control: no-store`:
/// a cached 200 served during a drain flip would route new connections to a
/// dying instance.
async fn readyz(
    State(server): State<Arc<EnhancedGameServer>>,
) -> (
    [(axum::http::HeaderName, &'static str); 1],
    axum::http::StatusCode,
) {
    let status = if server.is_draining() {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    } else {
        axum::http::StatusCode::OK
    };
    ([(CACHE_CONTROL, "no-store")], status)
}

/// Aborts a spawned task if the owning future exits before joining it.
struct TaskAbortGuard(tokio::task::AbortHandle);

impl Drop for TaskAbortGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn wait_for_task_shutdown(mut shutdown: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() || shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn supervise_serve_and_cleanup(
    serve: impl Future<Output = std::io::Result<()>>,
    cleanup_shutdown_tx: tokio::sync::watch::Sender<bool>,
    mut cleanup_task: tokio::task::JoinHandle<()>,
) -> anyhow::Result<()> {
    let _cleanup_abort = TaskAbortGuard(cleanup_task.abort_handle());
    tokio::pin!(serve);

    tokio::select! {
        serve_result = &mut serve => {
            let _ = cleanup_shutdown_tx.send(true);
            (&mut cleanup_task)
                .await
                .map_err(|error| anyhow::anyhow!("server cleanup task failed: {error}"))?;
            serve_result?;
            Ok(())
        }
        cleanup_result = &mut cleanup_task => {
            cleanup_result
                .map_err(|error| anyhow::anyhow!("server cleanup task failed: {error}"))?;
            anyhow::bail!("server cleanup task exited while the server was still running")
        }
    }
}

/// Start the server with both the WebSocket protocol and legacy relay support.
#[allow(dead_code)]
pub async fn run_server(
    addr: std::net::SocketAddr,
    server_config: ServerConfig,
    cors_origins: String,
) -> anyhow::Result<()> {
    let origin_policy = OriginPolicy::parse(&cors_origins)?;
    let socket_send_buffer_bytes = server_config.websocket_config.socket_send_buffer_bytes;
    // Create storage configuration
    let database_config = DatabaseConfig::from_env()?;

    let game_server = EnhancedGameServer::new(
        server_config.clone(),
        crate::config::ProtocolConfig::default(),
        crate::config::RelayTypeConfig::default(),
        crate::config::SessionConfig::default(),
        crate::config::TurnConfig::default(),
        database_config,
        crate::config::MetricsConfig::default(),
        crate::config::CoordinationConfig::default(),
        crate::config::TransportSecurityConfig::default(),
        Vec::new(),
    )
    .await?;

    // Bind before starting background work so a port conflict cannot leave a
    // detached task retaining the server. The header-read deadline serve path
    // applies the same accepted-socket configuration as bind_serve_listener.
    let listener = bind_tcp_listener(addr, socket_send_buffer_bytes)?;
    let timeouts = HttpServeTimeouts::production(std::time::Duration::from_secs(
        server_config.websocket_config.http_header_read_timeout_secs,
    ));

    // Keep cleanup scoped to this serving future. Normal return signals and
    // joins it; cancellation drops the guard and aborts it.
    let (cleanup_shutdown_tx, cleanup_shutdown_rx) = tokio::sync::watch::channel(false);
    let cleanup_server = game_server.clone();
    let cleanup_task = tokio::spawn(async move {
        cleanup_server
            .cleanup_task_until(wait_for_task_shutdown(cleanup_shutdown_rx))
            .await;
    });

    // Create router with CORS configuration
    let app = create_standalone_router_with_origin_policy(origin_policy).with_state(game_server);

    // Accepted sockets are configured for low-latency relay (issue #197).
    tracing::info!(%addr, "Starting enhanced Signal Fish server");
    tracing::info!(
        deployment_mode = "single_instance",
        room_state = "in_memory",
        room_affinity_required = true,
        session_handoff = false,
        "Deployment contract: one process owns each room; losing the process loses its rooms"
    );

    // Library convenience path has no shutdown choreography: the sender is
    // never triggered, so the deadline stays armed without ever cutting the
    // serve loop short. Named binding: a tuple temporary here would keep the
    // receiver alive only by accident of expression evaluation order.
    let (_never_shutdown_tx, never_shutdown_rx) = tokio::sync::watch::channel(false);
    supervise_serve_and_cleanup(
        serve_with_http_header_deadline(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
            timeouts,
            never_shutdown_rx,
        ),
        cleanup_shutdown_tx,
        cleanup_task,
    )
    .await
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "routes_tests.rs"]
mod tests;
