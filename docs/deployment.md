# Deployment

Guide for deploying Signal Fish Server in production.

## Docker Deployment

### Pull and Run

```bash
docker pull ghcr.io/ambiguous-interactive/signal-fish-server:latest

docker run -d \
  --name signal-fish \
  -p 3536:3536 \
  -v ./config.json:/app/config.json:ro \
  ghcr.io/ambiguous-interactive/signal-fish-server:latest

```

### Custom Config

Mount your config file:

```bash

docker run -d \
  -p 3536:3536 \
  -v ./config.json:/app/config.json:ro \
  -v ./logs:/app/logs \
  ghcr.io/ambiguous-interactive/signal-fish-server:latest

```

### Environment Variables

```bash

docker run -d \
  -p 3536:3536 \
  -e SIGNAL_FISH__PORT=8080 \
  -e SIGNAL_FISH__SERVER__DEFAULT_MAX_PLAYERS=16 \
  -e SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST=true \
  -e SIGNAL_FISH__SECURITY__METRICS_AUTH_TOKEN=change-me \
  -e 'SIGNAL_FISH__SECURITY__ALLOWED_APPS=[{"app_id":"my-game","app_name":"My Game"}]' \
  ghcr.io/ambiguous-interactive/signal-fish-server:latest

```

`security.require_metrics_auth` defaults to `true`, so any deployment running the secure defaults must also set `SIGNAL_FISH__SECURITY__METRICS_AUTH_TOKEN` (or disable metrics auth
explicitly for a trusted network) — the server otherwise exits at startup with the missing-credentials validation error.

## Docker Compose

```yaml

services:
  signal-fish:
    image: ghcr.io/ambiguous-interactive/signal-fish-server:latest
    ports:

      - "3536:3536"

    volumes:

      - ./config.json:/app/config.json:ro
      - ./logs:/app/logs

    environment:

      - RUST_LOG=info
      - SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST=true
      - SIGNAL_FISH__SECURITY__METRICS_AUTH_TOKEN=change-me
      - 'SIGNAL_FISH__SECURITY__ALLOWED_APPS=[{"app_id":"my-game","app_name":"My Game"}]'

    restart: unless-stopped
    healthcheck:
      test:
        - CMD-SHELL
        - >-
          curl -fsS --max-time 2 http://localhost:3536/v2/health ||
          curl -fkSs --max-time 2
          --config "$${SF_HEALTHCHECK_CURL_CONFIG:-/dev/null}"
          https://localhost:3536/v2/health
      interval: 30s
      timeout: 10s
      retries: 3

```

The image health check supports both the default HTTP listener and built-in HTTPS. When `client_auth` is `require`, mount a curl config readable by the container user and set
`SF_HEALTHCHECK_CURL_CONFIG` to its path. The config must name the health probe's client certificate and key, for example:

```text
cert = "/run/secrets/health-client.pem"
key = "/run/secrets/health-client-key.pem"
```

### TURN Relay Profile

For WebRTC sessions (Protocol v3), the repository's `docker-compose.yml` includes an optional coturn service behind the `turn` compose profile:

```bash
export TURN_STATIC_AUTH_SECRET="$(openssl rand -hex 32)"
docker compose --profile turn up -d
```

A plain `docker compose up` is unchanged. See the [TURN deployment guide](deployment-turn.md) for the matching server `[turn]` configuration, the ephemeral credential scheme,
secret rotation, and why TURN is self-hosted only.

## Production Configuration

```json

{
  "port": 3536,
  "server": {
    "default_max_players": 8,
    "ping_timeout": 30,
    "room_cleanup_interval": 60,
    "max_rooms_per_game": 5000,
    "max_rooms": 10000,
    "empty_room_timeout": 180,
    "inactive_room_timeout": 1800,
    "reconnection_window": 300,
    "enable_reconnection": true
  },
  "rate_limit": {
    "max_room_creations": 5,
    "time_window": 60,
    "max_join_attempts": 20,
    "max_signals": 600,
    "max_signal_errors": 60
  },
  "logging": {
    "dir": "logs",
    "enable_file_logging": false,
    "rotation": "daily",
    "format": "json"
  },
  "security": {
    "cors_origins": "https://yourgame.com",
    "enforce_app_id_allowlist": true,
    "allowed_apps": [{"app_id": "my-game", "app_name": "My Game"}],
    "max_message_size": 65536,
    "max_outbound_message_size": 8388608,
    "max_connections_per_ip": 64,
    "max_connections": 20000
  },
  "websocket": {
    "enable_batching": true,
    "batch_size": 10,
    "batch_interval_ms": 16
  }
}

```

Expose `/v2/client-config` and `/v3/client-config` through the same proxy and CORS policy as their WebSocket endpoints. Clients read the configured outbound receive ceiling there
before opening a socket.

## Reverse Proxy Setup

### nginx

Define a structured access log in nginx's `http` context so one failed client attempt can be joined to both proxy and Signal Fish logs. The client-generated probe attempt ID
remains available even when no application response arrives. The two `$upstream_http_*` values come from the application's upgrade response; empty values mean nginx did not observe
those diagnostics, which may indicate an earlier failure, framework rejection, or response-header stripping.

```nginx

log_format signal_fish_upgrade escape=json
    '{"time":"$time_iso8601",'
    '"nginx_request_id":"$request_id",'
    '"probe_attempt_id":"$http_x_signal_fish_probe_attempt_id",'
    '"status":$status,"upstream_status":"$upstream_status",'
    '"signal_fish_request_id":"$upstream_http_x_signal_fish_request_id",'
    '"signal_fish_upgrade_outcome":"$upstream_http_x_signal_fish_upgrade_outcome"}';

upstream signal_fish {
    server 127.0.0.1:3536;
}

server {
    listen 443 ssl http2;
    server_name signal.yourgame.com;

    ssl_certificate /path/to/cert.pem;
    ssl_certificate_key /path/to/key.pem;

    access_log /var/log/nginx/signal-fish-access.log signal_fish_upgrade;

    location ~ ^/(v2|v3)/ws$ {
        proxy_pass http://signal_fish;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Signal-Fish-Probe-Attempt-Id $http_x_signal_fish_probe_attempt_id;

        # WebSocket timeouts
        proxy_read_timeout 86400s;
        proxy_send_timeout 86400s;
    }

    location /v2/health {
        proxy_pass http://signal_fish;
        proxy_set_header Host $host;
    }

    location /metrics {
        proxy_pass http://signal_fish;
        proxy_set_header Host $host;

        # Optional: restrict metrics access
        allow 10.0.0.0/8;
        deny all;
    }
}

```

### Caddy

```text

signal.yourgame.com {
    @websocket path /v2/ws /v3/ws
    reverse_proxy @websocket localhost:3536 {
        header_up X-Real-IP {remote_host}
    }

    reverse_proxy /v2/health localhost:3536
    reverse_proxy /metrics localhost:3536
}

```

### Without a reverse proxy, behind a CDN

A CDN such as CloudFront can face clients while the server terminates TLS and takes over the jobs that an origin nginx does (#1975, #1993, #1994).
Each nginx job has a server setting:

| nginx job | Server setting |
| --- | --- |
| TLS termination and certificate renewal | `security.transport.tls` (built-in TLS), and `SIGHUP` reloads a renewed certificate ([reload](run-modes.md#reload-the-tls-certificate)) |
| Refuse requests that did not come through the CDN | `security.origin_gate` with the secret that the CDN adds as a custom origin header ([gate](run-modes.md#origin-header-gate)) |
| Route only some paths | `security.origin_gate.allowed_paths`; other paths get 404 |
| Pass the client address | `security.origin_gate.client_ip_source`, so the per-IP limit counts clients, not CDN edges |
| Add security headers | `security.security_headers` ([headers](run-modes.md#security-headers)) |
| Log the probe attempt ID | The upgrade log lines carry `probe_attempt_id` from `X-Signal-Fish-Probe-Attempt-Id` ([health checks](#health-checks)) |
| Local health check on loopback | `security.origin_gate.exempt_loopback`: loopback peers need no header and reach every path |

```bash
export SIGNAL_FISH__SECURITY__TRANSPORT__TLS__ENABLED=true
export SIGNAL_FISH__SECURITY__TRANSPORT__TLS__CERTIFICATE_PATH=/etc/ssl/signal-fish/fullchain.pem
export SIGNAL_FISH__SECURITY__TRANSPORT__TLS__PRIVATE_KEY_PATH=/etc/ssl/signal-fish/privkey.pem
export SIGNAL_FISH__SECURITY__ORIGIN_GATE__ENABLED=true
export SIGNAL_FISH__SECURITY__ORIGIN_GATE__SECRET="$ORIGIN_SECRET"
export SIGNAL_FISH__SECURITY__ORIGIN_GATE__ALLOWED_PATHS='["/v2/health","/v2/ws","/v3/ws","/v2/client-config","/v3/client-config"]'
export SIGNAL_FISH__SECURITY__ORIGIN_GATE__EXEMPT_LOOPBACK=true
export SIGNAL_FISH__SECURITY__ORIGIN_GATE__CLIENT_IP_SOURCE=cloudfront-viewer-address
export SIGNAL_FISH__SECURITY__SECURITY_HEADERS=true
```

List every path that clients use. Clients read `/v2/client-config` or `/v3/client-config` before they connect (see above), so the example keeps
them; leave them out only when clients get their configuration elsewhere.

On the CDN side:

- Set the viewer protocol policy to HTTPS only, so clients connect with `wss://` and never in plain text.

- Point the origin at the server's TLS listener: protocol policy HTTPS only, and the HTTPS port of the server (3536 unless `port` or a port mapping changes
  it). The origin domain name must match a name in the server certificate.
- Add the secret as a custom origin header named `x-signal-fish-origin` (or the name in `security.origin_gate.header`).
- Use the managed `CachingDisabled` cache policy. The server sends no `Cache-Control` header, so a caching policy can keep serving a `/v2/health` 200
  after the origin fails.
- Forward the viewer headers that the server reads. AWS documents that the managed `AllViewerExceptHostHeader` origin request policy forwards every
  viewer header except `Host`, plus the viewer location headers, `CloudFront-Viewer-Address` among them. A custom policy must list at least:
  - `Sec-WebSocket-Key`, `Sec-WebSocket-Version`, `Sec-WebSocket-Protocol` and `Sec-WebSocket-Extensions`, for the WebSocket handshake;
  - `Origin`, when `security.cors_origins` is a list. The server accepts an upgrade without `Origin` for native clients, so a policy that drops it
    bypasses the browser origin check;
  - `X-Signal-Fish-Probe-Attempt-Id`, for probe correlation;
  - `CloudFront-Viewer-Address`, with `cloudfront-viewer-address`. Without it, the server keeps the CDN edge address. To confirm that it arrives, leave `logging.level` unset
    (the default) and run with `RUST_LOG=signal_fish_server::security::origin_gate=debug`: a request without it logs `origin gate: no valid client
    address header`.
- Keep the CDN's own response headers policy, if any, from adding the same five headers again.

Limits:

- The gate answers a request, not a connection. A client that reaches the origin address directly can still open TCP and TLS connections and get 403. Allow only
  the CDN to reach the port, for example with CloudFront's origin-facing managed prefix list in the security group.
- A proxy also absorbs idle and slowloris-style connections; see [idle connections](#idle-connections-and-http2) for the deadlines that the server applies itself.
- The gate does not cover the `legacy-fullmesh` listener. Do not expose that port.
- A health checker that is not on loopback, such as a load balancer or a Kubernetes kubelet, gets 403 without the gate header and 404 for a path outside
  `allowed_paths`. The security group must also admit the checker's source address, which is not in the CDN's prefix list. The checker must use
  HTTPS and send the header (a kubelet `httpGet` probe takes `httpHeaders`). Otherwise, run the check on the host or in the container over loopback.

### Idle Connections and HTTP/2

The signaling routes accept HTTP/1.1 WebSocket upgrades with GET and HTTP/2 WebSocket upgrades with extended CONNECT (RFC 8441). A reverse proxy must support extended CONNECT to
carry an HTTP/2 WebSocket connection upstream. TLS clients can negotiate HTTP/2 through ALPN. Token-binding v2 also supports both transports. HTTP/1.1 clients use their
`Sec-WebSocket-Key`; HTTP/2 clients send the `x-signalfish-token-binding-key` application header. Proxies must preserve this header on extended CONNECT. Required binding rejects an
upgrade without the subprotocol or client key. See the [client contract](configuration-recipes.md#v2-wire-contract).

The server reaps parked pre-upgrade connections by itself:

- HTTP/1.1: a header-read deadline (`websocket.http_header_read_timeout_secs`) closes clients that open a request and never finish the headers.
- HTTP/2: hyper applies no header deadline, so the server arms a keep-alive PING cycle instead. A client that completes the h2 preface and then sends nothing is closed when it
  misses the PING acknowledgement.

A client that answers the PINGs but never sends a request still holds its connection. Put an h2-capable reverse proxy with its own idle timeout in front of the server for that
case. The proxy then also absorbs slowloris-style connection exhaustion before it reaches the server.

## Cloud Providers

### AWS (ECS Fargate)

```json

{
  "family": "signal-fish-server",
  "networkMode": "awsvpc",
  "requiresCompatibilities": ["FARGATE"],
  "cpu": "256",
  "memory": "512",
  "containerDefinitions": [
    {
      "name": "signal-fish",
      "image": "ghcr.io/ambiguous-interactive/signal-fish-server:latest",
      "portMappings": [
        {
          "containerPort": 3536,
          "protocol": "tcp"
        }
      ],
      "environment": [
        {
          "name": "SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST",
          "value": "true"
        },
        {
          "name": "SIGNAL_FISH__SECURITY__ALLOWED_APPS",
          "value": "[{\"app_id\":\"my-game\",\"app_name\":\"My Game\"}]"
        }
      ],
      "logConfiguration": {
        "logDriver": "awslogs",
        "options": {
          "awslogs-group": "/ecs/signal-fish",
          "awslogs-region": "us-east-1",
          "awslogs-stream-prefix": "ecs"
        }
      }
    }
  ]
}

```

### Google Cloud Run

```bash

signal_fish_env_vars='^@^SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST=true'
signal_fish_env_vars+='@SIGNAL_FISH__SECURITY__ALLOWED_APPS='
signal_fish_env_vars+='[{"app_id":"my-game","app_name":"My Game"}]'

gcloud run deploy signal-fish \
  --image ghcr.io/ambiguous-interactive/signal-fish-server:latest \
  --platform managed \
  --region us-central1 \
  --port 3536 \
  --set-env-vars "$signal_fish_env_vars" \
  --allow-unauthenticated \
  --max-instances 10

```

### Kubernetes

```yaml

apiVersion: apps/v1
kind: Deployment
metadata:
  name: signal-fish-server
spec:
  replicas: 3
  selector:
    matchLabels:
      app: signal-fish
  template:
    metadata:
      labels:
        app: signal-fish
    spec:
      containers:

      - name: signal-fish

        image: ghcr.io/ambiguous-interactive/signal-fish-server:latest
        ports:

        - containerPort: 3536

        env:

        - name: SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST

          value: "true"
        - name: SIGNAL_FISH__SECURITY__ALLOWED_APPS

          value: '[{"app_id":"my-game","app_name":"My Game"}]'
        volumeMounts:

        - name: config

          mountPath: /app/config.json
          subPath: config.json
        livenessProbe:
          httpGet:
            path: /v2/health
            port: 3536
          initialDelaySeconds: 10
          periodSeconds: 30
        readinessProbe:
          httpGet:
            path: /v2/health
            port: 3536
          initialDelaySeconds: 5
          periodSeconds: 10
      volumes:

      - name: config

        configMap:
          name: signal-fish-config
---
apiVersion: v1
kind: Service
metadata:
  name: signal-fish-service
spec:
  selector:
    app: signal-fish
  ports:

  - protocol: TCP

    port: 80
    targetPort: 3536
  type: LoadBalancer

```

## Monitoring

### Health Checks

```bash

curl http://localhost:3536/v2/health

```

Returns `200 OK` when healthy.

That HTTP route proves ordinary request forwarding only; it does not exercise a TLS terminator's WebSocket admission or nginx's upgrade path. Probe the complete public route
separately with repeated simultaneous clients:

```bash

bash scripts/probe-websocket-upgrades.sh \
  wss://signal.yourgame.com/v2/ws 20

```

The probe requires `curl` and OpenSSL. It ignores default curl configuration files so proxy, redirect, header, trace, TLS, and output settings cannot change the request or retained
evidence. It generates a fresh random `Sec-WebSocket-Key` for every peer and verifies the complete RFC 6455 response: HTTP 101, `Upgrade`, `Connection`, and the key-derived
`Sec-WebSocket-Accept`. Each request also sends and prints a non-secret random `X-Signal-Fish-Probe-Attempt-Id`; the nginx log field above joins a client-side failure to the proxy
request even when application response headers are absent. When a proxy CONNECT or interim response precedes the origin response, only the final response header block is validated
and reported. Failure output is limited to the HTTP status line and non-sensitive RFC 6455 or Signal Fish correlation/outcome fields. The probe does not replay cookies,
authorization or vendor response headers, or raw `curl` stderr into scheduled logs and retained artifacts. Each request allows five seconds to connect within a ten-second total
request budget, so DNS/TCP/TLS setup cannot consume the entire window before the server has a chance to return HTTP 101.

Every application-handled response carries a unique `x-signal-fish-request-id` and a machine-readable `x-signal-fish-upgrade-outcome`. Accepted upgrades use `accepted`; deliberate
HTTP rejections identify `rejected_origin`, `rejected_draining`, `rejected_token_binding_offer`, `rejected_token_binding_negotiation` (a client-fault 4xx), or
`rejected_server_fault` (a server-fault 5xx — an invalid token-binding configuration that bypassed process validation, or a CSPRNG failure — kept out of the client-fault lane so a
server regression cannot masquerade as a client attack). An accepted upgrade whose socket handover fails after the 101 response (the transport died mid-handover) additionally logs
a warning with the same request ID and counts `signal_fish_websocket_upgrades_failed_after_accept_total` (reported beside the outcome lanes, not part of them: the attempts/outcomes
conservation sum is unaffected). The server logs the same fields with the transport peer IP and status. Behind a reverse proxy, `peer_ip` is normally the proxy's address; Signal
Fish does not infer an end-client address from untrusted forwarding headers. Each probe request sends a fresh `x-signal-fish-probe-attempt-id`. When the request carries exactly
one such header of 1 to 64 ASCII letters, digits or hyphens, the server adds it to the same log lines as `probe_attempt_id` (#1994); other values are not logged. Missing headers
mean the probe cannot confirm that the handler completed; possible causes include DNS, TLS, listener or reverse-proxy failure, framework rejection, and an intermediary stripping
response headers. Correlate the printed probe attempt ID with the server log, and with the proxy's request ID when a proxy is in front, before assigning the boundary. Rejected
upgrades are logged at most once per peer and outcome in each quiet period, so a repeated rejection may appear only as a `suppressed_repeats` count.

The JSON snapshot exposes the same conservation boundary at `metricsSnapshot.connections.websocket_upgrades`. Prometheus exports `signal_fish_websocket_upgrade_attempts_total` and
`signal_fish_websocket_upgrade_outcomes_total{outcome=...}`; after in-flight handlers settle, attempts equal the sum of all outcomes. The repository's scheduled Public WebSocket
Upgrade Probe runs this check against the configured public endpoint four times daily and retains its per-request evidence for 30 days. If runs for the same endpoint overlap, the
newer scheduled or manual run cancels the stale one so the retained result describes the latest probe window. Set the repository variable `SIGNAL_FISH_PUBLIC_WS_URL` to the
operated `ws://` or `wss://` endpoint before relying on scheduled monitoring. A manual dispatch can override it with `endpoint_url`; if neither value is configured, the workflow
fails before attempting a network request.

### Metrics

JSON metrics:

```bash

curl http://localhost:3536/metrics

```

Prometheus metrics:

```bash

curl http://localhost:3536/metrics/prom

```

Protocol-v3 delivery outcomes are exported as `signal_fish_websocket_delivery_class_outcomes_total{class,outcome}`. The corresponding raw JSON snapshot is available with
`/metrics?includeSnapshot=true` at `metricsSnapshot.connections.delivery_by_class`. At quiescence, each class's `attempted` count equals the sum of its terminal outcomes; sustained
`abandoned`, `dropped_full`, or `unsupported_format` values deserve operator attention, while `superseded` and `dropped` may be intentional class policy.

Socket I/O is exported as `signal_fish_socket_writes_total`, `signal_fish_socket_write_bytes_total`, `signal_fish_socket_reads_total`, and `signal_fish_socket_read_bytes_total`.
They count read and write calls that move at least one byte on the TCP sockets that this process accepts, below TLS and WebSocket framing. End-of-stream reads and
zero-byte writes do not count. All HTTP traffic counts, including metrics scrapes. A partial write counts once. Embedders that serve through `bind_serve_listener`
and `axum::serve` are not counted.

Live writes of queued items are exported as the `signal_fish_websocket_flush_frames` histogram (`_bucket{le=...}`, `_sum`, `_count`), with buckets at 1, 2, 4, 8 and 16 frames.
Each write counts once, with the frames it flushed; control and queued `DeliveryReport` writes count as 1. `_sum / _count` is the mean number of frames per flush. A mean near 1
means that each write found one frame ready. That is normal for sparse traffic, and it is also what happens with `websocket.enable_batching` on, because timer batching flushes
each frame alone. Close flushes, Pings, close frames, pending unsupported-format reports and undeliverable-data notices are not counted. The JSON snapshot has the same data at
`metricsSnapshot.connections.websocket_flush_frames`.

Game-data codecs (#2057) have three counters. The JSON snapshot has the same data at `metricsSnapshot.connections.game_data_codecs`.

- `signal_fish_game_data_codec_frames_relayed_total{codec}` counts admitted codec frames, one per frame. `codec` is `zstd` or `zstd_stream`.
- `signal_fish_game_data_codec_frames_withheld_total{reason}` counts codec frame deliveries that the writer withheld, one per recipient. `codec` means that the recipient did not
  negotiate the codec. `format` means that its game-data format is not the frame's `enc`. `barrier` means that the recipient's room index is above the basis of the
  sender's last stream reset, or that the writer has no room index for the recipient. A recipient can already be in the room at such a reset, when the sender chose the basis
  before it read the join announcement. A steady `barrier` rate means that senders reset late, or not at all, after members join or reconnect.
- `signal_fish_game_data_codec_resync_requests_total{outcome}` counts `GameDataCodecResync` requests. `relayed` means that the server accepted the request and started an
  asynchronous relay to the sender. The relay sends nothing when the requester or the sender changed its room index before the send, and the count stays. `rate_limited` came
  within one second of an earlier request from the same requester to the same sender index in the same room. `dropped` named the requester itself, an unknown or retired index,
  a spectator, or a member without `zstd_stream`.

### Rate-Limit Rejection Forensics

The global rejection counters say that the server rejects. The server log says who. Each limiter writes two info lines per affected player or room per window:

- The first rejection of a budget in a window logs `Player exceeded a rate budget` with `player_id`, `budget` (`signal`, `relay_bandwidth`, `join_attempt`, `room_creation`, or
  `signal_error`), and `window_reset_in_secs`. The room aggregate ceiling logs the same shape with `room_id`.
- The next enforcement call after the window rolls over logs the `... rejections in the elapsed window` summary with the per-budget counts.

This bound holds regardless of rejection volume: a flooding player costs at most one first-rejection line per exceeded budget plus one summary line per window. Rejections also stay
visible per player through the library stats API (`RoomRateLimiter::get_player_stats`), which reports the current window's per-budget rejection counts.

### Prometheus Configuration

```yaml

scrape_configs:

  - job_name: 'signal-fish'

    scrape_interval: 15s
    static_configs:

      - targets: ['signal-fish:3536']

    metrics_path: /metrics/prom

```

## Scaling Considerations

Signal Fish Server's supported topology is one active, in-memory process per routing domain. A room, its WebSocket routes, reconnect records, and relay counters all live on that
process; losing it loses the room. Generic load- balancer stickiness is not enough because the room code arrives after the WebSocket upgrade.

Scale the process vertically, or place an application-owned room directory in front of separate deployments so it selects the room home **before** clients connect. Do not put
interchangeable active processes behind a round-robin or cookie-sticky load balancer: a misrouted join can silently create a second room with the same public code.

See the [single-instance deployment contract](architecture/single-instance-deployment.md) for the proven two-process failure catalog and drain procedure, and the [scaling
architecture notes](architecture/scaling.md) for capacity drivers and future extension seams.

## Resource Requirements

Typical resource usage per instance:

- **CPU**: 0.25-0.5 cores (idle), 1-2 cores (active)
- **Memory**: 128-512 MB (depends on room count)
- **Network**: Low bandwidth (WebSocket messages are small)

### Measured Capacity

One v0.17.0 server process (the release binary, with built-in TLS) held these numbers of rooms at the same time, with a 99th percentile delivery latency of 50 ms or less:

| Rooms | t4g.micro (2 vCPUs, 1 GiB) | c7g.xlarge (4 vCPUs, 8 GiB) |
| --- | --- | --- |
| 2 players, captured browser play, `zstd_stream` | 1,287 | 3,872 |
| 32 players, captured browser play, `zstd_stream` | 24 | 72 |
| 64 players, 256-byte messages at 10 per second | 10 | 26 |
| 128 players, 256-byte messages at 10 per second | 2 | 5 |
| 8-player lobbies that start at different times, one 256-byte message per player per second | 2,594 | 10,564 |
| 2 players, near idle | 14,230 | Not measured |

- These are the highest counts that passed, so plan for fewer rooms. Your message sizes and rates decide your own limit: run a load test.
- The t4g.micro used the interrupt moderation setting in
  [Memory per Connection and Host Network Settings](#memory-per-connection-and-host-network-settings).
- **Network limit of the t4g.micro.** Its sustained rate is about 64 Mbit/s in each direction, and a higher rate is possible only for a short time. At the sustained rate, it holds
  10 of the 32-player rooms, 532 of the lobbies, and none of the 64-player or 128-player rooms. The 2-player counts stay below the network limit.
- The default limits stop a server before some of these counts: `security.max_connections` is 20,000, `server.max_rooms` is 10,000, and `server.max_rooms_per_game` is 5,000.
  Raise them for a host that has the capacity.

### One Thread for Each Larger Room

With `server.core_runtimes` set to `true`, the server starts one more thread for each CPU and runs each larger room in one of them, so that the room's messages do not move between
threads. The server does not pin these threads to a CPU. Release builds for Unix systems have this setting, and it is off by default. In two test windows with
captured browser play, it changed the number of rooms that a host can serve:

| Rooms | t4g.micro (2 vCPUs, 1 GiB) | c7g.xlarge (4 vCPUs, 8 GiB) |
| --- | --- | --- |
| 2 players | -9% and 0% | +5% and +5% |
| 8 players | +26% and +20% | +46% and +54% |
| 32 players | +19% and +12% | +8% and +4% |
| Mix of 2, 8 and 32 players | +34% and +16% | +28% and +34% |

- **Turn it on** when most of your traffic comes from rooms of three or more players. The server then also merges more messages into one packet: 8-player rooms on the t4g.micro
  sent 23% fewer bytes in the second window.
- **Leave it off** when most rooms have two players and the host shares its CPUs, as a t4g.micro does. Such a host gains nothing for these rooms, and can hold fewer.
- **Dedicated CPUs:** set `server.core_runtimes_min_connections` to `2`, as on the c7g.xlarge here, so that rooms of two also get a thread. Keep the default of `3` on shared CPUs.
- **Memory:** in lobbies of eight players, the server process used 12% to 13% more memory on the t4g.micro. Near-idle rooms of two used 2% to 3% more.

### Memory per Connection and Host Network Settings

Measured on an AWS t4g.micro (2 vCPUs, 1 GiB) with v0.17.0:

- **Near-idle connections.** The server held 28,460 connections with 495 MiB of RSS plus kernel socket memory, or about 18 KiB per connection. At 31,306 connections it reached the
  640 MiB memory limit of the test. v0.16.3 and earlier use about 86 KiB per connection.
- **Active play.** A connection in a room that sends game data uses more: 25 KiB in 2-player rooms, and up to 97 KiB in 128-player rooms. In those rooms the CPU or the network is the
  limit before the memory.
- **After connections close.** The server keeps a record of each player for reconnection, for `server.reconnection_window` (300 s by default). `security.max_connections` does not limit
  the number of records. A record and its room use about 3.2 KB of heap for each player, so players who connect and disconnect again within one window add to the memory of the open
  connections. A shorter window holds fewer records.
- **Limit to set.** The default `security.max_connections` of 20,000 is for a host of this size. That is about 350 MiB with every connection open, and leaves memory for the operating
  system, for reconnection records and for bursts of messages. On a smaller host, set a lower limit. For v0.16.3 and earlier, use about 7,000 on a t4g.micro: the host ran out of
  memory at 7,750 connections, which is below the default of those versions (10,000).
- **Open files.** Each connection uses one file descriptor, and many systems start a process with a limit of 1,024. Set the limit above `security.max_connections`, for example with
  `LimitNOFILE=` in a systemd unit, `--ulimit nofile=` in Docker, or `ulimit -n` in a shell. At the limit, open connections continue, but a new connection or health check gets no
  answer until another connection closes. The log then has `accept error` with `Too many open files`.
- On another host, measure two things at a known connection count: the server's RSS plus kernel socket memory with the connections open, and the
  server's RSS after they close, with the records of a full window. Set the cap so that both fit in host memory.
- On AWS instances with the ENA network driver, fixed interrupt moderation can let a small host serve more rooms. In a replay of captured browser play with the
  `zstd_stream` codec on a t4g.micro, it gave 33% more 2-player rooms, 19% more 32-player rooms, and no more 8-player rooms. It does not change the
  memory limit of near-idle rooms. Run `ethtool -C <dev> adaptive-rx off rx-usecs 256 tx-usecs 256` at each boot. It adds at most 0.256 ms to a packet.
  Other instance types were not measured.

`docs/development/games-per-server.md` has the measurements.

## Logging

Set log level:

```bash
RUST_LOG=info cargo run

```

Levels: `trace`, `debug`, `info`, `warn`, `error`

Enable file logging:

```json

{
  "logging": {
    "enable_file_logging": true,
    "dir": "logs",
    "filename": "server.log",
    "rotation": "daily",
    "format": "json"
  }
}

```

## Security Checklist

- [ ] Enable app-ID allowlisting (`enforce_app_id_allowlist: true`) where per-app
      admission policy is needed
- [ ] Treat app IDs as public labels; deprecated `app_secret` input is discarded
      and is not a client credential
- [ ] Configure CORS origins (not `*`)
- [ ] Serve signaling over `wss://` (TLS) — mandatory for WebRTC: DTLS fingerprints travel in the SDP through
      the signaling channel, so plaintext `ws://` lets an on-path attacker defeat WebRTC encryption (see the
      [TURN deployment guide](deployment-turn.md#signaling-must-run-over-wss))
- [ ] Set rate limits appropriately
- [ ] Limit max_connections_per_ip
- [ ] Enable metrics authentication
- [ ] Use a reverse proxy (nginx/Caddy)
- [ ] Monitor rejected public app-ID attempts
- [ ] Rotate TURN and metrics secrets regularly

## Next Steps

- [Configuration](configuration.md) - Full configuration reference
- [Application identification](authentication.md) - Public app-ID trust boundary
- [TURN Deployment](deployment-turn.md) - TURN relay for WebRTC sessions
- [Scaling Architecture](architecture/scaling.md) - Single-process capacity and externally routed isolated deployments
