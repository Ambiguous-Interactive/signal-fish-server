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
    listen_on(reusable_socket(addr)?, addr, socket_send_buffer_bytes)
}

/// Bind `count` listeners that share one port, as [`bind_tcp_listener`] does
/// for one. The kernel spreads new connections over them.
///
/// Another server that already listens on the port is an error, also when it
/// shares its port in the same way.
#[cfg(all(feature = "core-runtimes", unix))]
pub fn bind_shared_tcp_listeners(
    addr: SocketAddr,
    socket_send_buffer_bytes: u32,
    count: std::num::NonZeroUsize,
) -> std::io::Result<Vec<std::net::TcpListener>> {
    // The kernel lets two servers of one user share a port, and would then
    // split the connections between them. So first claim the port: only one
    // socket can listen on it without `SO_REUSEPORT`, and none can while
    // another server listens. The claim also picks the port for port 0.
    let claim = reusable_socket(addr)?;
    claim.bind(addr)?;
    let claim = claim.listen(1)?;
    let addr = claim.local_addr()?;
    // Now this server's own listeners may join. Another server still fails at
    // its claim, now because of this one and later because of the listeners.
    socket2::SockRef::from(&claim).set_reuse_port(true)?;
    // A connection that reaches the claim itself is reset at the end. That is
    // possible only during these few system calls, before the server starts.
    (0..count.get())
        .map(|_| {
            let socket = reusable_socket(addr)?;
            socket.set_reuseport(true)?;
            listen_on(socket, addr, socket_send_buffer_bytes)?.into_std()
        })
        .collect()
}

fn reusable_socket(addr: SocketAddr) -> std::io::Result<TcpSocket> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    Ok(socket)
}

fn listen_on(
    socket: TcpSocket,
    addr: SocketAddr,
    socket_send_buffer_bytes: u32,
) -> std::io::Result<TcpListener> {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Servers that start together must not share a port: one of them starts.
    #[cfg(all(feature = "core-runtimes", target_os = "linux"))]
    #[test]
    #[cfg_attr(miri, ignore)]
    fn one_of_several_servers_gets_a_shared_port() {
        const SERVERS: usize = 3;
        const ROUNDS: usize = 1_500;
        let count = std::num::NonZeroUsize::MIN.saturating_add(1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let free_port = || {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
            listener.local_addr().expect("its address")
        };
        let mut started = [0; SERVERS + 1];
        for _ in 0..ROUNDS {
            let address = free_port();
            let barrier = std::sync::Barrier::new(SERVERS);
            let servers = std::thread::scope(|scope| {
                let starts = [(); SERVERS].map(|()| {
                    scope.spawn(|| {
                        let _runtime = runtime.enter();
                        barrier.wait();
                        bind_shared_tcp_listeners(address, 0, count)
                    })
                });
                // Every result lives until all servers have tried.
                starts.map(|start| start.join().expect("a start"))
            });
            for error in servers.iter().filter_map(|server| server.as_ref().err()) {
                assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse, "{error}");
            }
            started[servers.iter().filter(|server| server.is_ok()).count()] += 1;
        }
        assert_eq!(started, [0, ROUNDS, 0, 0], "rounds by servers that started");
    }

    async fn hold_owner_forever<T>(_owner: T) {
        std::future::pending::<()>().await;
    }

    /// Minimal test server for probe-handler tests (same construction shape
    /// as the binary's shutdown-drain tests).
    async fn probe_test_server() -> Arc<EnhancedGameServer> {
        EnhancedGameServer::new(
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
        .expect("failed to construct probe test server")
    }
    /// Readiness vs liveness contract (issue #521): `/readyz` flips to 503
    /// the moment the drain commits, while `/health` stays liveness-only and
    /// keeps answering 200 — an orchestrator probing readiness removes the
    /// instance from rotation without mistaking a draining-but-gracefully-
    /// closing process for a dead one. The verdict is `Cache-Control:
    /// no-store` so no intermediary can serve a stale 200 across the flip.
    #[tokio::test]
    async fn readyz_flips_to_503_on_drain_while_health_stays_200() {
        let server = probe_test_server().await;

        let (headers, status) = readyz(State(server.clone())).await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "a fresh server must report ready"
        );
        assert_eq!(
            headers[0].0,
            axum::http::header::CACHE_CONTROL,
            "the readiness verdict must carry cache headers"
        );
        assert_eq!(headers[0].1, "no-store");
        assert_eq!(
            health_check(State(server.clone()))
                .await
                .expect("health must be 200 while not draining"),
            "OK",
            "a fresh server must be live"
        );

        server.begin_shutdown_drain();

        let (_, status) = readyz(State(server.clone())).await;
        assert_eq!(
            status,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "a draining server must report not-ready so deploy tooling stops routing"
        );
        assert!(
            health_check(State(server.clone())).await.is_ok(),
            "the drain must not change liveness: /health stays 200"
        );
    }

    #[tokio::test]
    async fn serve_supervisor_propagates_cleanup_task_panics() {
        let (cleanup_shutdown_tx, _) = tokio::sync::watch::channel(false);
        let cleanup_task = tokio::spawn(async {
            panic!("injected cleanup failure");
        });

        let error = supervise_serve_and_cleanup(
            std::future::pending::<std::io::Result<()>>(),
            cleanup_shutdown_tx,
            cleanup_task,
        )
        .await
        .expect_err("cleanup panic must terminate the serving future");

        assert!(
            error.to_string().contains("server cleanup task failed")
                && error.to_string().contains("panicked"),
            "unexpected cleanup failure: {error}"
        );
    }

    #[tokio::test]
    async fn serve_supervisor_signals_and_joins_cleanup_after_serve_returns() {
        let (cleanup_shutdown_tx, cleanup_shutdown_rx) = tokio::sync::watch::channel(false);
        let cleanup_task = tokio::spawn(wait_for_task_shutdown(cleanup_shutdown_rx));

        supervise_serve_and_cleanup(async { Ok(()) }, cleanup_shutdown_tx, cleanup_task)
            .await
            .expect("normal serve return should stop and join cleanup");
    }

    #[tokio::test]
    async fn cancelling_polled_serve_supervisor_releases_cleanup_owner() {
        let owner = Arc::new(());
        let owner_weak = Arc::downgrade(&owner);
        let task_owner = Arc::clone(&owner);
        let cleanup_task = tokio::spawn(async move {
            hold_owner_forever(task_owner).await;
        });
        let (cleanup_shutdown_tx, _) = tokio::sync::watch::channel(false);
        let serve_polled = Arc::new(tokio::sync::Notify::new());
        let serve_polled_for_task = Arc::clone(&serve_polled);
        let supervisor = tokio::spawn(supervise_serve_and_cleanup(
            async move {
                serve_polled_for_task.notify_one();
                std::future::pending::<std::io::Result<()>>().await
            },
            cleanup_shutdown_tx,
            cleanup_task,
        ));
        serve_polled.notified().await;
        drop(owner);
        assert!(owner_weak.upgrade().is_some());

        supervisor.abort();
        let _ = supervisor.await;
        tokio::time::timeout(tokio::time::Duration::from_secs(1), async {
            while owner_weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelling the supervisor should abort cleanup and release its owner");
    }

    #[test]
    fn fallible_router_constructors_return_invalid_origin_configuration() {
        for result in [
            try_create_router("https://game.example/path").map(|_| ()),
            try_create_standalone_router("https://game.example/path").map(|_| ()),
            try_websocket_route_v3("https://game.example/path").map(|_| ()),
        ] {
            let error = result.expect_err("invalid Origin configuration must be returned");
            assert!(
                error
                    .to_string()
                    .contains("not a canonical serialized browser origin"),
                "unexpected validation error: {error}"
            );
        }
    }

    #[tokio::test]
    async fn run_server_rejects_invalid_origin_configuration_before_side_effects() {
        let error = run_server(
            "127.0.0.1:0".parse().expect("parse loopback address"),
            ServerConfig::default(),
            "https://game.example/path".to_string(),
        )
        .await
        .expect_err("invalid Origin configuration must stop server startup");

        assert!(
            error.to_string().contains("invalid security.cors_origins"),
            "unexpected startup error: {error}"
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn accepted_socket_preserves_listener_send_buffer_bound() {
        const REQUESTED_BYTES: u32 = 32 * 1_024;
        // Linux commonly reports exactly twice the request. macOS applies its
        // own accepted-socket rounding (for example, 65,328 for a 32-KiB
        // request). The cross-platform contract is the bounded kernel handoff,
        // not byte-for-byte equality with a pre-connect probe socket.
        const MAX_EFFECTIVE_BYTES: u32 = REQUESTED_BYTES * 2;

        let listener = bind_tcp_listener(
            "127.0.0.1:0".parse().expect("parse loopback address"),
            REQUESTED_BYTES,
        )
        .expect("bind bounded listener");
        let addr = listener.local_addr().expect("read listener address");
        let accept = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept loopback client");
            let stream = stream.into_std().expect("convert accepted stream");
            TcpSocket::from_std_stream(stream)
                .send_buffer_size()
                .expect("read accepted send buffer")
        });

        let client = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect loopback client");
        let accepted = accept.await.expect("accept task panicked");
        drop(client);

        assert!(
            accepted <= MAX_EFFECTIVE_BYTES,
            "accepted socket SO_SNDBUF {accepted} exceeded the configured \
             two-times effective ceiling {MAX_EFFECTIVE_BYTES}"
        );
    }

    /// Regression: issue #197 — accepted WebSocket sockets must disable Nagle's
    /// algorithm (`TCP_NODELAY`) so small bidirectional relay frames are not
    /// stalled ~40-90 ms by the Nagle × delayed-ACK interaction on loopback.
    ///
    /// Exercises the [`bind_serve_listener`] tap_io seam directly, so
    /// deleting the nodelay wiring fails this test rather than shipping
    /// silently. The header-deadline serve loop shares the same
    /// [`configure_accepted_socket`] call, pinned by
    /// [`serve_loop_configures_accepted_sockets_with_the_shared_helper`].
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn regression_197_accepted_socket_disables_nagle() {
        use axum::serve::Listener;

        let listener =
            bind_serve_listener("127.0.0.1:0".parse().expect("parse loopback address"), 0)
                .expect("bind listener");
        let addr = listener.local_addr().expect("read listener address");
        let accept = tokio::spawn(async move {
            let mut listener = listener;
            let (io, _) = listener.accept().await;
            io.nodelay().expect("read TCP_NODELAY on accepted socket")
        });

        let client = TcpStream::connect(addr)
            .await
            .expect("connect loopback client");
        let nodelay = accept.await.expect("accept task panicked");
        drop(client);

        assert!(
            nodelay,
            "accepted socket must have TCP_NODELAY enabled to avoid Nagle × \
             delayed-ACK relay stalls (issue #197)"
        );
    }

    /// Regression: issue #197 — the TLS serve path must disable Nagle on the raw
    /// TCP stream before the handshake. Exercises [`ConfiguredAcceptor`], the
    /// acceptor `main` installs on the `axum_server` TLS stack.
    #[cfg(feature = "tls")]
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn regression_197_tls_acceptor_disables_nagle() {
        use axum_server::accept::Accept;

        let listener = bind_tcp_listener("127.0.0.1:0".parse().expect("parse loopback address"), 0)
            .expect("bind listener");
        let addr = listener.local_addr().expect("read listener address");
        let accept = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept loopback client");
            let (mut stream, ()) = ConfiguredAcceptor
                .accept(stream, ())
                .await
                .expect("configured acceptor");
            // The TLS path counts raw socket writes below TLS (issue #1923).
            let before = crate::websocket::ACCEPTED_SOCKET_IO.sample().writes;
            tokio::io::AsyncWriteExt::write_all(&mut stream, b"x")
                .await
                .expect("write through the counted stream");
            assert!(crate::websocket::ACCEPTED_SOCKET_IO.sample().writes > before);
            stream
                .get_ref()
                .nodelay()
                .expect("read TCP_NODELAY on accepted socket")
        });

        let client = TcpStream::connect(addr)
            .await
            .expect("connect loopback client");
        let nodelay = accept.await.expect("accept task panicked");
        drop(client);

        assert!(
            nodelay,
            "TLS ConfiguredAcceptor must enable TCP_NODELAY on the raw stream (issue #197)"
        );
    }

    /// The header-deadline serve loop must configure accepted sockets through
    /// the same shared [`configure_accepted_socket`] helper the tap_io and TLS
    /// seams use (issue #197 invariant). Source-pinned: the loop consumes the
    /// stream inside its own task, so the behavior-level assertion lives in
    /// the seam tests above.
    #[test]
    fn serve_loop_configures_accepted_sockets_with_the_shared_helper() {
        let source = include_str!("routes.rs");
        let serve_fn = source
            .split("pub async fn serve_with_http_header_deadline")
            .nth(1)
            .expect("serve_with_http_header_deadline must exist");
        let serve_body = serve_fn
            .split("\n}")
            .next()
            .expect("serve fn body delimited");
        assert!(
            serve_body.contains("configure_accepted_socket(&stream);"),
            "the header-deadline serve loop must call configure_accepted_socket on every              accepted stream so both plain paths share identical nodelay semantics"
        );
        assert!(
            serve_body.contains("try_join_next()"),
            "the serve loop must reap completed connection tasks; a JoinSet that only              joins at shutdown grows unboundedly with total connections served"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(miri, ignore)]
    async fn graceful_http_shutdown_preserves_an_active_response() {
        assert_http_drain_preserves_response(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(miri, ignore)]
    async fn dropped_http_shutdown_sender_preserves_an_active_response() {
        assert_http_drain_preserves_response(true).await;
    }

    // Issue #843: polling the completed shutdown future again drops the request.
    async fn assert_http_drain_preserves_response(drop_sender: bool) {
        use std::future::Future;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let router = axum::Router::new().route(
            "/held",
            axum::routing::get({
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                move || {
                    let entered = Arc::clone(&entered);
                    let release = Arc::clone(&release);
                    async move {
                        let wait = release.notified();
                        tokio::pin!(wait);
                        std::future::poll_fn(|cx| {
                            entered.notify_one();
                            wait.as_mut().poll(cx)
                        })
                        .await;
                        "finished"
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let serve_task = tokio::spawn(serve_with_http_header_deadline(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
            HttpServeTimeouts::production(Duration::from_secs(5)),
            shutdown_rx,
        ));
        let socket_io_before = crate::websocket::ACCEPTED_SOCKET_IO.sample();
        let request = b"GET /held HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(request).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the real request must reach its held response");
        if drop_sender {
            drop(shutdown_tx);
        } else {
            shutdown_tx.send(true).unwrap();
        }
        // Keep the response pending across shutdown. A real-time observation
        // gives the socket task a chance to repoll the completed signal.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let completed_early = serve_task.is_finished();
        release.notify_one();
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut response))
            .await
            .expect("shutdown must close the socket after the response")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), serve_task)
            .await
            .expect("the server must finish after its active request")
            .unwrap()
            .unwrap();
        assert!(!completed_early, "shutdown must retain the active request");
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with(b"finished"));
        // The plain path counts accepted-socket I/O (issue #1923). Other tests
        // share the process-wide counters, so only lower bounds hold.
        let socket_io = crate::websocket::ACCEPTED_SOCKET_IO.sample();
        assert!(socket_io.writes > socket_io_before.writes);
        assert!(socket_io.write_bytes - socket_io_before.write_bytes >= response.len() as u64);
        assert!(socket_io.reads > socket_io_before.reads);
        assert!(socket_io.read_bytes - socket_io_before.read_bytes >= request.len() as u64);
    }

    /// Issue #553: an HTTP/2 client that completes the connection preface and
    /// then parks must be reaped by the keep-alive cycle. hyper applies no
    /// header-read deadline to h2, so without keep-alive such a connection
    /// holds its fd, task, and buffers forever. Behavior-level: the reaping
    /// lives inside hyper, so only a real socket test observes it; short
    /// injected keep-alive values keep the test fast and deterministic.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn parked_h2_connection_is_reaped_by_the_keep_alive_cycle() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral test listener");
        let addr = listener.local_addr().expect("read test listener address");
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let serve_task = tokio::spawn(serve_with_http_header_deadline(
            listener,
            axum::Router::new().into_make_service_with_connect_info::<SocketAddr>(),
            HttpServeTimeouts {
                header_read_timeout: Duration::from_secs(60),
                h2_keep_alive_interval: Duration::from_millis(50),
                h2_keep_alive_timeout: Duration::from_millis(100),
            },
            shutdown_rx,
        ));

        let mut client = TcpStream::connect(addr)
            .await
            .expect("connect loopback client");
        // HTTP/2 connection preface (RFC 9113 section 3.4): the fixed octet
        // sequence followed by an empty SETTINGS frame.
        client
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .await
            .expect("write h2 preface");
        client
            .write_all(&[0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00])
            .await
            .expect("write empty SETTINGS frame");
        // Park without answering keep-alive PINGs: the server must close the
        // connection once the PING acknowledgement deadline passes.
        let mut drained = Vec::new();
        let reaped =
            tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut drained)).await;
        assert!(
            reaped.is_ok(),
            "the parked h2 connection must be reaped by the keep-alive cycle"
        );
        // A keep-alive PING (type 0x6, 8-byte payload) must precede the close:
        // a connection task killed by a missing h2 timer would close after the
        // SETTINGS alone, with no PING on the wire (hyper panics when the ping
        // sleep is scheduled).
        assert!(
            drained
                .windows(4)
                .any(|window| window == [0x00, 0x00, 0x08, 0x06]),
            "the server must send a keep-alive PING before closing; no PING in \
             {} bytes means the connection died without keep-alive",
            drained.len()
        );

        shutdown_tx
            .send(true)
            .expect("serve shutdown signal accepted");
        serve_task
            .await
            .expect("serve task joined")
            .expect("serve task stopped cleanly");
    }
}
