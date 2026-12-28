use crate::server::{canonical_json_len as json_size, EnhancedGameServer};
use crate::session_records::SESSIONS_RESPONSE_MAX_BYTES;
#[cfg(test)]
use crate::session_records::SESSION_RECORDS_ACTIVE_RESPONSE_CAP;
use crate::wall_time::{TimestampDisplay, TimestampSuffix};
use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::prometheus::render_prometheus_metrics;

/// Minimum quiet period between emitted metrics-endpoint warnings.
///
/// These endpoints are log-volume amplification vectors: every admitted log
/// line reaches the operator's sink(s), there is no HTTP rate limiter on the
/// routes, and one JSON log line per event would let a request loop grow log
/// volume indefinitely (anonymous rejection loops before any credential guess
/// matters; dashboard polls against a persistently oversized response). Sixty
/// seconds keeps the first signal and a periodic suppressed-count summary at
/// negligible volume.
const REJECTION_LOG_MIN_INTERVAL: Duration = Duration::from_secs(60);

const ROOM_LOOKUP_RESPONSE_MAX_BYTES: usize = 4096;

/// One decision to emit a throttled metrics-endpoint warning.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RejectionLogEmission<'a> {
    /// The first event after a quiet period (or ever).
    First { reason: &'a str },
    /// A quiet-period boundary reached while earlier same-reason events were
    /// suppressed; the count summarizes them.
    WithSuppressedCount { reason: &'a str, suppressed: u64 },
}

/// Emits at most one warning per [`REJECTION_LOG_MIN_INTERVAL`] per instance,
/// counting suppressed repeats so the next emission carries their number.
///
/// Instances exist for unauthorized-access rejections and for response
/// truncation events; each call supplies its own event message, so one
/// throttle type serves both without conflating their log lines.
///
/// The decision logic is pure (tests drive it with synthetic instants); the
/// handler maps a returned [`RejectionLogEmission`] to the actual `tracing::warn!`.
#[derive(Default)]
pub(crate) struct RejectionLogThrottle {
    state: Mutex<Option<(Instant, u64)>>,
}

impl RejectionLogThrottle {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record one rejected attempt at instant `now`.
    ///
    /// Returns the emission to log, or `None` when the rejection falls inside
    /// the quiet period following a previous emission. An elapsed quiet period
    /// is exactly `[min_interval, ∞)`; the comparison uses wall-clock-free
    /// monotonic arithmetic, so identical inputs give identical decisions.
    fn record_at<'a>(&self, reason: &'a str, now: Instant) -> Option<RejectionLogEmission<'a>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((last_emit, suppressed)) = state.as_mut() {
            if now.duration_since(*last_emit) < REJECTION_LOG_MIN_INTERVAL {
                // A u64 counter cannot saturate from log throttling alone.
                *suppressed = suppressed.saturating_add(1);
                return None;
            }
            let emission = RejectionLogEmission::WithSuppressedCount {
                reason,
                suppressed: *suppressed,
            };
            *state = Some((now, 0));
            return Some(emission);
        }
        *state = Some((now, 0));
        Some(RejectionLogEmission::First { reason })
    }

    /// Production entry point: decide and emit the warning in one step.
    ///
    /// `message` is the human-readable event line (it must fit every event
    /// class sharing this throttle instance); `reason` is the structured
    /// per-event field.
    pub(crate) fn record(&self, message: &'static str, reason: &'static str) {
        if let Some(emission) = self.record_at(reason, Instant::now()) {
            match emission {
                RejectionLogEmission::First { reason } => {
                    tracing::warn!(reason, message);
                }
                RejectionLogEmission::WithSuppressedCount { reason, suppressed } => {
                    tracing::warn!(reason, suppressed_repeats = suppressed, message);
                }
            }
        }
    }
}

async fn enforce_metrics_auth(
    headers: &HeaderMap,
    server: &EnhancedGameServer,
) -> Result<(), StatusCode> {
    let config = server.config();
    let Some(raw_header) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        server.metrics_rejection_log().record(
            "Unauthorized metrics access attempt",
            "missing Authorization header",
        );
        return Err(StatusCode::UNAUTHORIZED);
    };

    let Some(token) = raw_header.strip_prefix("Bearer ") else {
        server.metrics_rejection_log().record(
            "Unauthorized metrics access attempt",
            "invalid Authorization scheme",
        );
        return Err(StatusCode::UNAUTHORIZED);
    };

    if let Some(expected) = config.metrics_auth_token.as_deref() {
        // Constant-time compare so the bearer token is not recoverable via a
        // timing side-channel (shared crate-wide secret-comparison helper).
        if crate::security::constant_time_eq(token, expected) {
            tracing::debug!("Metrics access authorized via bearer token");
            return Ok(());
        }
    }

    server
        .metrics_rejection_log()
        .record("Unauthorized metrics access attempt", "token rejected");
    Err(StatusCode::UNAUTHORIZED)
}

/// Query parameters for the metrics endpoints.
///
/// Every reported counter is a **lifetime-cumulative total** since process
/// start; there is deliberately no `timeRange` windowing parameter. Unknown
/// query parameters are accepted and ignored. Clients that need a window can
/// filter the `dashboardCache.history` samples client-side by their
/// `fetchedAt` timestamps instead.
#[derive(serde::Deserialize)]
pub struct MetricsQuery {
    #[serde(default, rename = "includeSnapshot")]
    include_snapshot: bool,
}

/// Maximum serialized size of the `metricsSnapshot` response field.
///
/// The raw snapshot includes per-identity maps (slow-consumer eviction
/// attributions, per-app relay bytes) whose size grows with live traffic. The
/// endpoint is bearer-token-gated, but if metrics auth is ever relaxed the
/// snapshot echo must not become an unbounded disclosure and response-size
/// amplifier (issue #518). A snapshot above this cap is replaced by a small
/// truncation marker. The rest of the response is bounded too: dashboard
/// history is capped in sample count by config, every game-name map
/// (current view and per-sample) is entry-capped below, and the whole
/// response carries a byte budget ([`METRICS_RESPONSE_MAX_BYTES`], issue
/// #551).
const METRICS_SNAPSHOT_MAX_BYTES: usize = 128 * 1024;

/// Whole-response byte budget for the `/metrics` JSON response (issue #551).
///
/// Entry caps bound cardinality, not bytes: `dashboardCache.history` holds up
/// to 720 samples with two game-name maps each, and a raised
/// `protocol.max_game_name_length` multiplies that into tens of megabytes per
/// poll. When the budget is exceeded, the oldest history samples are dropped
/// (the newest survive) and the loss is marked `historyTruncated` /
/// `historySamplesDropped`; a response that is still oversized is replaced by
/// the same fail-visible truncation marker the snapshot uses.
const METRICS_RESPONSE_MAX_BYTES: usize = 1024 * 1024;

/// Enforce the whole-response byte budget (see [`METRICS_RESPONSE_MAX_BYTES`]).
///
/// Truncation is deterministic and fail-visible: the newest history samples
/// survive, the dropped count is reported in the response, and every
/// truncation goes through the throttled truncation log.
fn bounded_metrics_response(
    server: &EnhancedGameServer,
    mut response: serde_json::Value,
) -> serde_json::Value {
    let measured = json_size;
    if measured(&response) <= METRICS_RESPONSE_MAX_BYTES {
        return response;
    }

    // Size only the newest suffix and its first excluded sample.
    let history_taken = response
        .get_mut("dashboardCache")
        .and_then(|cache| cache.get_mut("history"))
        .map(std::mem::take);
    if let Some(serde_json::Value::Array(samples)) = history_taken {
        // The envelope is measured with an empty history and BOTH markers in
        // place (placeholder dropped count), so the kept suffix accounts for
        // everything around it.
        if let Some(cache) = response
            .get_mut("dashboardCache")
            .and_then(|cache| cache.as_object_mut())
        {
            cache.insert("history".to_string(), serde_json::Value::Array(Vec::new()));
            cache.insert(
                "historyTruncated".to_string(),
                serde_json::Value::Bool(true),
            );
            cache.insert("historySamplesDropped".to_string(), serde_json::json!(0));
        }
        // History depth is capped at 720, so the real dropped count is at
        // most three digits: four bytes cover the growth over the placeholder.
        let envelope_size = measured(&response).saturating_add(4);
        let budget_for_history = METRICS_RESPONSE_MAX_BYTES.saturating_sub(envelope_size);
        // Walk from the newest sample backwards; keep the longest suffix that
        // fits the budget. JSON separators are part of the cost: every sample
        // after the first adds one comma, and the brackets themselves match
        // the empty array already in the envelope.
        let mut suffix_bytes = 0usize;
        let mut any_kept = false;
        let kept_count: usize = samples
            .iter()
            .rev()
            .take_while(|sample| {
                let separator = usize::from(any_kept);
                let next = suffix_bytes
                    .saturating_add(measured(sample))
                    .saturating_add(separator);
                if next > budget_for_history {
                    false
                } else {
                    suffix_bytes = next;
                    any_kept = true;
                    true
                }
            })
            .count();
        let dropped = samples.len().saturating_sub(kept_count);
        let kept: Vec<serde_json::Value> = samples.into_iter().skip(dropped).collect();
        if let Some(cache) = response
            .get_mut("dashboardCache")
            .and_then(|cache| cache.as_object_mut())
        {
            cache.insert("history".to_string(), serde_json::Value::Array(kept));
            cache.insert(
                "historySamplesDropped".to_string(),
                serde_json::json!(dropped),
            );
        }
        server.metrics_truncation_log().record(
            "Metrics response history truncated",
            "response exceeded the byte budget",
        );
    }

    let size_bytes = measured(&response);
    if size_bytes <= METRICS_RESPONSE_MAX_BYTES {
        return response;
    }

    // Still oversized (pathological per-sample size): fail visibly, the same
    // way an oversized snapshot does.
    server.metrics_truncation_log().record(
        "Metrics response truncated",
        "response exceeded the byte budget even without history",
    );
    serde_json::json!({
        "truncated": true,
        "sizeBytes": size_bytes,
        "capBytes": METRICS_RESPONSE_MAX_BYTES,
    })
}

/// Maximum number of game-name entries kept in a game-name-keyed map of the
/// `/metrics` response (`roomsByGame`, `gamePercentiles`, and the same fields
/// in each `dashboardCache.history` sample).
///
/// Game names are client-chosen, so these maps can grow to one entry per live
/// game name. When more entries exist, the map keeps the first
/// [`METRICS_GAME_MAP_ENTRY_CAP`] entries in ascending game-name order and the
/// containing object gains a `<field>Truncated: true` marker (issue #518).
const METRICS_GAME_MAP_ENTRY_CAP: usize = 256;

/// Bound a game-name-keyed response map (see [`METRICS_GAME_MAP_ENTRY_CAP`]).
///
/// Returns the (possibly smaller) map and whether entries were dropped.
/// Survivors are the lexicographically first game names, so truncation is
/// deterministic across requests.
fn bounded_game_name_map(
    mut map: serde_json::Map<String, serde_json::Value>,
) -> (serde_json::Map<String, serde_json::Value>, bool) {
    if map.len() <= METRICS_GAME_MAP_ENTRY_CAP {
        return (map, false);
    }
    let mut prefix = std::collections::BinaryHeap::with_capacity(METRICS_GAME_MAP_ENTRY_CAP);
    for name in map.keys() {
        if prefix.len() < METRICS_GAME_MAP_ENTRY_CAP {
            prefix.push(name.as_str());
        } else if let Some(mut last) = prefix.peek_mut() {
            if name.as_str() < *last {
                *last = name;
            }
        }
    }
    let cutoff = prefix.peek().copied().unwrap_or_default().to_string();
    drop(prefix);
    map.retain(|name, _| name <= &cutoff);
    let bounded = map;
    (bounded, true)
}

/// Replace `map_field` in `response` with its bounded form, inserting
/// `marker_field: true` when entries were dropped and throttled-logging the
/// truncation with `reason` through `log`.
///
/// The handler always passes a top-level object and map-typed fields; any
/// other shape is restored verbatim (fail-open to the previous behavior).
fn bound_response_game_map(
    response: &mut serde_json::Value,
    map_field: &str,
    marker_field: &str,
    reason: &'static str,
    log: &RejectionLogThrottle,
) {
    let Some(taken) = response.get_mut(map_field).map(std::mem::take) else {
        return;
    };
    let serde_json::Value::Object(map) = taken else {
        // Not a map (the handler always builds objects here); restore it.
        if let Some(obj) = response.as_object_mut() {
            obj.insert(map_field.to_string(), taken);
        }
        return;
    };
    let (bounded, truncated) = bounded_game_name_map(map);
    if let Some(obj) = response.as_object_mut() {
        obj.insert(map_field.to_string(), serde_json::Value::Object(bounded));
        if truncated {
            obj.insert(marker_field.to_string(), serde_json::Value::Bool(true));
            log.record("Metrics response game-name map truncated", reason);
        }
    }
}

/// Bound the serialized `metricsSnapshot` response field.
///
/// Returns `value` unchanged when it serializes within
/// [`METRICS_SNAPSHOT_MAX_BYTES`]; otherwise returns a small truncation marker
/// carrying the measured size, so oversized snapshots fail visibly instead of
/// silently disappearing.
fn bounded_metrics_snapshot(
    server: &EnhancedGameServer,
    value: serde_json::Value,
) -> serde_json::Value {
    let size_bytes = json_size(&value);
    if size_bytes <= METRICS_SNAPSHOT_MAX_BYTES {
        return value;
    }
    server.metrics_truncation_log().record(
        "Metrics snapshot truncated",
        "metricsSnapshot exceeded the response cap",
    );
    serde_json::json!({
        "truncated": true,
        "sizeBytes": size_bytes,
        "capBytes": METRICS_SNAPSHOT_MAX_BYTES,
    })
}

/// Bound the serialized `/metrics/sessions` response.
///
/// Truncation is deterministic and fail-visible: the active list is capped in
/// the handler, the completed list is dropped first when the byte budget is
/// exceeded (the counts stay, the loss is flagged), and a still-oversized
/// response collapses to the truncation marker.
fn bounded_sessions_response(
    server: &EnhancedGameServer,
    mut value: serde_json::Value,
) -> serde_json::Value {
    let size_bytes = json_size(&value);
    if size_bytes <= SESSIONS_RESPONSE_MAX_BYTES {
        return value;
    }

    // First lever: drop the completed list, keep the counters. The
    // pre-truncation `completedCount` stays in the envelope, so the loss is
    // visible as count-vs-list disagreement plus the explicit flags.
    let omitted = value
        .get("completed")
        .and_then(|completed| completed.as_array())
        .map_or(0, Vec::len);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "completed".to_string(),
            serde_json::Value::Array(Vec::new()),
        );
        object.insert(
            "completedTruncated".to_string(),
            serde_json::Value::Bool(true),
        );
        object.insert("completedOmitted".to_string(), serde_json::json!(omitted));
    }
    let degraded_bytes = json_size(&value);
    if degraded_bytes <= SESSIONS_RESPONSE_MAX_BYTES {
        server.metrics_truncation_log().record(
            "Metrics sessions truncated",
            "/metrics/sessions completed list omitted above the response cap",
        );
        return value;
    }

    server.metrics_truncation_log().record(
        "Metrics sessions truncated",
        "/metrics/sessions response exceeded the response cap",
    );
    serde_json::json!({
        "truncated": true,
        "sizeBytes": degraded_bytes,
        "capBytes": SESSIONS_RESPONSE_MAX_BYTES,
    })
}

/// Query parameters for `/metrics/sessions` (issue #766).
#[derive(Debug, Default, serde::Deserialize)]
pub struct SessionsQuery {
    /// Completed-record cursor: return only completed records whose
    /// completion sequence exceeds this value, making scrape ingest gapless
    /// within the ring's retention window. The active list is a live
    /// snapshot and is unaffected.
    #[serde(default, rename = "since")]
    since: Option<u64>,
    /// Restrict both lists to records attributed to this application id.
    /// This scopes the response only — it is caller-side view filtering, not
    /// access control: the bearer token still grants every application's
    /// records. A malformed value fails the request (extractor 400).
    #[serde(default, rename = "applicationId")]
    application_id: Option<uuid::Uuid>,
}

/// Exact directory key for `/metrics/rooms/lookup`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoomLookupQuery {
    application_id: uuid::Uuid,
    game_name: String,
    room_code: String,
}

/// Find one published live room without the session-list cap.
///
/// Application filtering selects a view under the existing metrics token.
/// The database lookup observes publication and code ownership together.
/// A room may change or close after that observation; callers must still
/// handle join refusal and code reuse.
pub async fn room_lookup_handler(
    headers: HeaderMap,
    State(server): State<Arc<EnhancedGameServer>>,
    axum::extract::Query(query): axum::extract::Query<RoomLookupQuery>,
) -> axum::response::Result<axum::response::Json<serde_json::Value>> {
    if server.config().require_metrics_auth {
        enforce_metrics_auth(&headers, server.as_ref()).await?;
    }
    crate::protocol::validation::validate_game_name_with_config(
        &query.game_name,
        server.protocol_config(),
    )
    .and_then(|()| {
        crate::protocol::validation::validate_room_code_with_config(
            &query.room_code,
            server.protocol_config(),
        )
    })
    .map_err(|reason| (StatusCode::BAD_REQUEST, reason))?;
    if server.session_records().is_none() {
        return Ok(axum::response::Json(serde_json::json!({
            "available": false,
            "reason": "the configured database backend does not track session records",
        })));
    }
    let room = server
        .database()
        .get_room(&query.game_name, &query.room_code.to_ascii_uppercase())
        .await
        .map_err(|error| {
            tracing::warn!(%error, "Room lookup failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::response::Json(serde_json::json!({
                    "available": false,
                    "reason": "room lookup failed",
                })),
            )
        })?
        .filter(|room| room.application_id == Some(query.application_id))
        .map(|room| {
            serde_json::json!({
                "roomId": room.id,
                "applicationId": room.application_id,
                "gameName": room.game_name,
                "roomCode": room.code,
                "regionId": room.region_id,
            })
        });
    let value = serde_json::json!({"available": true, "room": room});
    if json_size(&value) > ROOM_LOOKUP_RESPONSE_MAX_BYTES {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            axum::response::Json(serde_json::json!({
                "available": false,
                "reason": "room lookup exceeds the response size limit",
            })),
        )
            .into());
    }
    Ok(axum::response::Json(value))
}

/// Session records endpoint (issues #708, #763, #766) - one record per room,
/// active and completed, so consumers can derive per-session views (room
/// length, roster churn, transport outcome, traffic, where a room lived)
/// without a packet capture or aggregate scrape. Bearer-token-gated and
/// size-bounded like `/metrics`.
///
/// With `?applicationId=`, both lists (and their counts) describe the
/// filtered view; the process-lifetime drop counters stay global. With
/// `?since=`, only the completed list is cursor-filtered.
pub async fn sessions_metrics_handler(
    headers: axum::http::HeaderMap,
    State(server): State<Arc<EnhancedGameServer>>,
    axum::extract::Query(query): axum::extract::Query<SessionsQuery>,
) -> axum::response::Result<axum::response::Json<serde_json::Value>> {
    // Check authentication if required (same posture as `/metrics`).
    if server.config().require_metrics_auth {
        enforce_metrics_auth(&headers, server.as_ref()).await?;
    }
    let Some(records) = server.session_records() else {
        return Ok(axum::response::Json(serde_json::json!({
            "available": false,
            "reason":
                "the configured database backend does not track session records",
        })));
    };
    let snapshot = records.response_snapshot(query.since, query.application_id);
    let active_omitted = snapshot.active_count.saturating_sub(snapshot.active.len());
    let mut value = serde_json::to_value(&snapshot)
        .unwrap_or_else(|_| serde_json::json!({ "truncated": true }));
    if let Some(object) = value.as_object_mut() {
        object.insert("available".to_string(), serde_json::Value::Bool(true));
        if active_omitted > 0 {
            object.insert("activeTruncated".to_string(), serde_json::Value::Bool(true));
            object.insert(
                "activeOmitted".to_string(),
                serde_json::json!(active_omitted),
            );
        }
    }
    Ok(axum::response::Json(bounded_sessions_response(
        server.as_ref(),
        value,
    )))
}

/// Metrics API endpoint - returns real data from server metrics
pub async fn metrics_handler(
    headers: axum::http::HeaderMap,
    State(server): State<Arc<EnhancedGameServer>>,
    axum::extract::Query(query): axum::extract::Query<MetricsQuery>,
) -> axum::response::Result<axum::response::Json<serde_json::Value>> {
    // Check authentication if required
    if server.config().require_metrics_auth {
        enforce_metrics_auth(&headers, server.as_ref()).await?;
    }
    // Get current time
    // Wall clock (durable record): the age readout is derived from the
    // snapshot's durable wall stamp for API consumers; the staleness
    // decision itself runs on monotonic time (see DashboardMetricsCache).
    let now = jiff::Timestamp::now();

    let dashboard_metrics = server.dashboard_metrics_view().await;
    let rooms_by_game = dashboard_metrics.rooms_by_game;
    let player_percentiles = dashboard_metrics.player_percentiles;
    let game_percentiles = dashboard_metrics.game_percentiles;
    let active_rooms = dashboard_metrics.active_rooms;
    let cache_fetched_at = dashboard_metrics
        .fetched_at
        .map(|ts| TimestampDisplay(ts, TimestampSuffix::Offset).to_string());
    let cache_age_seconds = dashboard_metrics
        .fetched_at
        .map(|ts| u64::try_from(now.duration_since(ts).as_secs()).unwrap_or(0));
    let cache_history: Vec<serde_json::Value> = dashboard_metrics
        .history
        .into_iter()
        .map(|entry| {
            let mut sample = serde_json::json!({
                "fetchedAt": TimestampDisplay(entry.fetched_at, TimestampSuffix::Offset).to_string(),
                "activeRooms": entry.active_rooms,
                "activeConnections": entry.active_connections,
                "roomsCreated": entry.rooms_created,
                "roomsByGame": entry.rooms_by_game,
                "playerPercentiles": entry.player_percentiles,
                "gamePercentiles": entry.game_percentiles,
            });
            // Each history sample carries the same client-chosen game-name
            // maps as the current view; bound them identically (issue #518).
            bound_response_game_map(
                &mut sample,
                "roomsByGame",
                "roomsByGameTruncated",
                "roomsByGame history map truncated",
                server.metrics_truncation_log(),
            );
            bound_response_game_map(
                &mut sample,
                "gamePercentiles",
                "gamePercentilesTruncated",
                "gamePercentiles history map truncated",
                server.metrics_truncation_log(),
            );
            sample
        })
        .collect();

    // Get server metrics
    let metrics_snapshot = server.metrics.snapshot().await;

    // Create response with real data
    let mut response = serde_json::json!({
        "playerPercentiles": player_percentiles,
        "roomsByGame": rooms_by_game,
        "gamePercentiles": game_percentiles,
        "activeRooms": active_rooms,
        "timestamp": TimestampDisplay(now, TimestampSuffix::Offset).to_string(),
        "dashboardCache": {
            "fetchedAt": cache_fetched_at,
            "ageSeconds": cache_age_seconds,
            "stale": dashboard_metrics.stale,
            "lastError": dashboard_metrics.last_error,
            "refreshIntervalSeconds": dashboard_metrics.refresh_interval_secs,
            "history": cache_history,
        },
        "serverMetrics": {
            "connections": {
                "total": metrics_snapshot.connections.total_connections,
                "active": metrics_snapshot.connections.active_connections,
                "disconnections": metrics_snapshot.connections.disconnections
            },
            "rooms": {
                "created": metrics_snapshot.rooms.rooms_created,
                "joined": metrics_snapshot.rooms.rooms_joined,
                "deleted": metrics_snapshot.rooms.rooms_deleted
            },
            "rateLimiting": {
                "total_rejections": metrics_snapshot.rate_limiting.rate_limit_rejections,
                "auth_rejections": metrics_snapshot.rate_limiting.auth_rejections,
                "room_creation_rejections":
                    metrics_snapshot.rate_limiting.room_creation_rejections,
                "join_attempt_rejections":
                    metrics_snapshot.rate_limiting.join_attempt_rejections,
                "signal_rejections": metrics_snapshot.rate_limiting.signal_rejections,
                "signal_error_rejections":
                    metrics_snapshot.rate_limiting.signal_error_rejections,
                "relay_bandwidth_rejections":
                    metrics_snapshot.rate_limiting.relay_bandwidth_rejections,
                "relay_room_bandwidth_rejections":
                    metrics_snapshot.rate_limiting.relay_room_bandwidth_rejections,
                "inbound_error_reply_rejections":
                    metrics_snapshot.rate_limiting.inbound_error_reply_rejections
            }
        }
    });

    if query.include_snapshot {
        if let Ok(snapshot_value) = serde_json::to_value(&metrics_snapshot) {
            if let Some(obj) = response.as_object_mut() {
                obj.insert(
                    "metricsSnapshot".to_string(),
                    bounded_metrics_snapshot(&server, snapshot_value),
                );
            }
        }
    }

    // Game names are client-chosen, so both maps can grow to one entry per
    // live game name; bound them before the response leaves the server.
    bound_response_game_map(
        &mut response,
        "roomsByGame",
        "roomsByGameTruncated",
        "roomsByGame map truncated",
        server.metrics_truncation_log(),
    );
    bound_response_game_map(
        &mut response,
        "gamePercentiles",
        "gamePercentilesTruncated",
        "gamePercentiles map truncated",
        server.metrics_truncation_log(),
    );

    // Whole-response byte budget (issue #551): entry caps bound cardinality,
    // not bytes; this is the fail-visible backstop.
    let response = bounded_metrics_response(&server, response);

    Ok(axum::response::Json(response))
}

/// Prometheus metrics endpoint (text format, version 0.0.4)
pub async fn prometheus_metrics_handler(
    headers: axum::http::HeaderMap,
    State(server): State<Arc<EnhancedGameServer>>,
) -> axum::response::Result<axum::response::Response> {
    use axum::http::header::{HeaderValue, CONTENT_TYPE};
    use axum::response::IntoResponse;

    if server.config().require_metrics_auth {
        enforce_metrics_auth(&headers, server.as_ref()).await?;
    }

    let snapshot = server.metrics.snapshot().await;
    let queue_sample = server.outbound_queue_sample();
    let live_sample = server.live_state_sample().await;
    let body = render_prometheus_metrics(
        &snapshot,
        &queue_sample,
        &live_sample,
        &super::ACCEPTED_SOCKET_IO.sample(),
        tokio::time::Instant::now(),
    );
    let headers = [(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    )];

    Ok((headers, body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::DatabaseConfig;
    use crate::server::ServerConfig;
    use axum::http::header::AUTHORIZATION;
    use axum::http::HeaderMap;

    #[test]
    #[ignore = "isolated metrics size scratch-memory profile; run in a fresh process"]
    fn metrics_json_size_memory_profile() {
        let value = serde_json::Value::Array(
            (0..720)
                .map(|index| serde_json::json!({"sample": index, "padding": "x".repeat(65_536)}))
                .collect(),
        );
        let baseline = std::env::var_os("METRICS_JSON_SIZE_BASELINE").is_some();
        let started = Instant::now();
        let mut size = 0;
        for _ in 0..4 {
            size = if baseline {
                serde_json::to_vec(std::hint::black_box(&value))
                    .unwrap()
                    .len()
            } else {
                json_size(std::hint::black_box(&value))
            };
            std::hint::black_box(size);
        }
        assert!(size > 47_000_000);
        println!(
            "METRICS_JSON_SIZE_PROFILE baseline={baseline} samples=720 bytes={size} elapsed_us={}",
            started.elapsed().as_micros()
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn history_truncation_matches_independent_serialized_suffixes() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        for (count, padding, envelope_padding) in [
            (0, 0, 0),
            (1, 7, 0),
            (3, 524_288, 0),
            (8, 196_608, 0),
            (720, 1407, 0),
            (720, 1500, 0),
            (3, 7, METRICS_RESPONSE_MAX_BYTES),
        ] {
            let samples: Vec<_> = (0..count)
                .map(|index| {
                    serde_json::json!({
                        "index": index,
                        "padding": "x".repeat(padding),
                        "escaped": "鱼\n\"\\\0",
                        "mixed": [null, true, -123, index],
                    })
                })
                .collect();
            let original = serde_json::json!({
                "current": "y".repeat(envelope_padding),
                "dashboardCache": {"history": samples},
            });
            let mut expected = original.clone();
            if serde_json::to_vec(&original).unwrap().len() > METRICS_RESPONSE_MAX_BYTES {
                expected["dashboardCache"] = serde_json::json!({
                    "history": [], "historyTruncated": true, "historySamplesDropped": 0,
                });
                let empty_bytes = serde_json::to_vec(&expected).unwrap().len() + 4;
                let dropped = (0..=count)
                    .find(|&dropped| {
                        empty_bytes + serde_json::to_vec(&samples[dropped..]).unwrap().len() - 2
                            <= METRICS_RESPONSE_MAX_BYTES
                    })
                    .unwrap_or(count);
                expected["dashboardCache"]["history"] = serde_json::json!(&samples[dropped..]);
                expected["dashboardCache"]["historySamplesDropped"] = serde_json::json!(dropped);
                let size = serde_json::to_vec(&expected).unwrap().len();
                if size > METRICS_RESPONSE_MAX_BYTES {
                    expected = serde_json::json!({"truncated": true, "sizeBytes": size, "capBytes": METRICS_RESPONSE_MAX_BYTES});
                }
            }
            assert_eq!(
                bounded_metrics_response(&server, original),
                expected,
                "count={count}, padding={padding}, envelope={envelope_padding}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "isolated dashboard-history truncation profile; run in a fresh process"]
    async fn metrics_history_truncation_profile() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        let response = serde_json::json!({
            "activeRooms": 7,
            "dashboardCache": {"history": (0..720).map(|index| serde_json::json!({
                "sample": index, "padding": "x".repeat(65_536)
            })).collect::<Vec<_>>()},
        });
        let started = Instant::now();
        let bounded = bounded_metrics_response(&server, response);
        let elapsed = started.elapsed().as_micros();
        let history = bounded["dashboardCache"]["history"].as_array().unwrap();
        assert_eq!(history.last().unwrap()["sample"], 719);
        let bytes = serde_json::to_vec(&bounded).unwrap();
        assert!(bytes.len() <= METRICS_RESPONSE_MAX_BYTES);
        println!(
            "METRICS_HISTORY_PROFILE kept={} dropped={} bytes={} elapsed_us={elapsed}",
            history.len(),
            bounded["dashboardCache"]["historySamplesDropped"],
            bytes.len()
        );
    }

    /// Data-driven: a snapshot within the cap passes through byte-identical;
    /// an oversized snapshot is replaced by a truncation marker that is small,
    /// fail-visible (carries the measured size), and itself within the cap.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn bounded_metrics_snapshot_passes_through_or_truncates_visibly() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        let small = serde_json::json!({ "connections": { "total": 7_u64 } });
        assert_eq!(
            bounded_metrics_snapshot(&server, small.clone()),
            small,
            "a snapshot within the cap must be returned unchanged"
        );

        let oversized = serde_json::Value::Array(vec![
            serde_json::json!({ "padding": "x".repeat(64) });
            (METRICS_SNAPSHOT_MAX_BYTES / 32) + 1
        ]);
        let serialized_size = serde_json::to_vec(&oversized)
            .expect("a constructed value always serializes")
            .len();
        assert!(serialized_size > METRICS_SNAPSHOT_MAX_BYTES);

        let bounded = bounded_metrics_snapshot(&server, oversized);
        let bounded_size = serde_json::to_vec(&bounded)
            .expect("a constructed value always serializes")
            .len();
        assert!(
            bounded_size <= METRICS_SNAPSHOT_MAX_BYTES,
            "the replacement marker must itself respect the cap"
        );
        assert_eq!(bounded["truncated"], serde_json::Value::Bool(true));
        assert_eq!(
            bounded["sizeBytes"],
            serde_json::json!(serialized_size),
            "the marker must report the measured pre-truncation size"
        );
        assert_eq!(
            bounded["capBytes"],
            serde_json::json!(METRICS_SNAPSHOT_MAX_BYTES)
        );
    }

    /// A `/metrics/sessions` response above the cap degrades in visible
    /// steps: the completed list is omitted first (counters survive), then a
    /// still-oversized response collapses to the truncation marker. The
    /// active list is capped in the handler, not here.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn bounded_sessions_response_omits_completed_first_then_fails_visibly() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        let session = |padding: usize| {
            serde_json::json!({
                "roomId": uuid::Uuid::new_v4(),
                "padding": "x".repeat(padding),
            })
        };

        // Step 1: the completed list alone exceeds the cap. It is dropped,
        // the counts and the omission flags stay, and the result fits.
        let completed_len = (SESSIONS_RESPONSE_MAX_BYTES / 512) + 1;
        let oversized = serde_json::json!({
            "activeCount": 1,
            "completedCount": completed_len,
            "active": [session(0)],
            "completed": (0..completed_len).map(|_| session(512)).collect::<Vec<_>>(),
        });
        let degraded = bounded_sessions_response(&server, oversized);
        let degraded_size = serde_json::to_vec(&degraded)
            .expect("a constructed value always serializes")
            .len();
        assert!(
            degraded_size <= SESSIONS_RESPONSE_MAX_BYTES,
            "the degraded response must respect the cap"
        );
        assert_eq!(degraded["truncated"], serde_json::Value::Null);
        assert_eq!(
            degraded["completed"],
            serde_json::json!([]),
            "the completed list is the first lever"
        );
        assert_eq!(
            degraded["completedCount"],
            serde_json::json!(completed_len),
            "the true pre-truncation count stays visible"
        );
        assert_eq!(
            degraded["completedTruncated"],
            serde_json::Value::Bool(true)
        );
        assert_eq!(
            degraded["completedOmitted"],
            serde_json::json!(completed_len)
        );
        assert_eq!(degraded["active"].as_array().map(Vec::len), Some(1));

        // Step 2: even without the completed list the response is oversized.
        // The whole response collapses to the truncation marker.
        let huge_active = serde_json::json!({
            "activeCount": 1,
            "completedCount": 0,
            "active": [session(SESSIONS_RESPONSE_MAX_BYTES * 2)],
            "completed": [],
        });
        let collapsed = bounded_sessions_response(&server, huge_active);
        assert_eq!(collapsed["truncated"], serde_json::Value::Bool(true));
        assert_eq!(
            collapsed["capBytes"],
            serde_json::json!(SESSIONS_RESPONSE_MAX_BYTES)
        );
    }

    /// The active list is capped deterministically: the oldest records
    /// survive (the snapshot's order), the envelope counters keep their
    /// pre-truncation values, and the omission is flagged.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn sessions_handler_caps_the_active_list_with_visible_omission() {
        let server = build_metrics_test_server(ServerConfig {
            metrics_auth_token: Some("test-metrics-token".to_string()),
            ..ServerConfig::default()
        })
        .await;
        let records = server
            .session_records()
            .expect("the in-memory backend tracks session records");
        for _ in 0..(SESSION_RECORDS_ACTIVE_RESPONSE_CAP + 2) {
            let room = worst_case_session_room();
            records.record_created(&room, true);
        }

        let snapshot = records.snapshot();
        assert_eq!(
            snapshot.active_count,
            SESSION_RECORDS_ACTIVE_RESPONSE_CAP + 2,
            "the registry keeps every active record; only the response is capped"
        );

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer test-metrics-token"
                .parse()
                .expect("static header value"),
        );
        let response = sessions_metrics_handler(
            headers,
            State(Arc::clone(&server)),
            axum::extract::Query(SessionsQuery::default()),
        )
        .await
        .expect("handler responds");
        let value = response.0;
        assert_eq!(
            value["active"].as_array().map(Vec::len),
            Some(SESSION_RECORDS_ACTIVE_RESPONSE_CAP),
            "the oldest records survive the cap"
        );
        assert_eq!(value["activeTruncated"], serde_json::Value::Bool(true));
        assert_eq!(value["activeOmitted"], serde_json::json!(2));
        assert_eq!(
            value["activeCount"],
            serde_json::json!(SESSION_RECORDS_ACTIVE_RESPONSE_CAP + 2),
            "the counter keeps its pre-truncation value"
        );
    }

    /// Issue #551: a response within the budget passes through byte-identical.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn bounded_metrics_response_passes_small_responses_through() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        let small = serde_json::json!({
            "activeRooms": 3,
            "dashboardCache": { "history": [ { "activeRooms": 2 } ] },
        });
        assert_eq!(
            bounded_metrics_response(&server, small.clone()),
            small,
            "a response within the budget must be returned unchanged"
        );
    }

    /// Issue #551: an oversized response keeps the NEWEST history samples,
    /// reports the dropped count, and lands strictly inside the budget.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn bounded_metrics_response_drops_oldest_history_until_within_budget() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        // ~300 samples x ~8 KB each far exceeds the 1 MiB budget.
        let fat_sample = |index: usize| {
            serde_json::json!({
                "fetchedAt": format!("2026-09-08T00:00:{index:02}Z"),
                "padding": "x".repeat(8 * 1024),
            })
        };
        let sample_count = 300;
        let samples: Vec<serde_json::Value> = (0..sample_count).map(fat_sample).collect();
        let response = serde_json::json!({
            "activeRooms": 1,
            "dashboardCache": { "history": samples },
        });
        let oversized = serde_json::to_vec(&response)
            .expect("a constructed value always serializes")
            .len();
        assert!(oversized > METRICS_RESPONSE_MAX_BYTES);

        let bounded = bounded_metrics_response(&server, response);
        let bounded_size = serde_json::to_vec(&bounded)
            .expect("a constructed value always serializes")
            .len();
        assert!(
            bounded_size <= METRICS_RESPONSE_MAX_BYTES,
            "the bounded response must respect the budget"
        );
        assert_eq!(
            bounded["dashboardCache"]["historyTruncated"],
            serde_json::Value::Bool(true),
            "history loss must be fail-visible"
        );
        let dropped = bounded["dashboardCache"]["historySamplesDropped"]
            .as_u64()
            .expect("dropped count must be a number");
        let dropped = usize::try_from(dropped).expect("dropped count fits in usize");
        assert!(
            dropped > 0 && dropped < sample_count,
            "some but not all samples must survive, got dropped={dropped}"
        );
        let kept = bounded["dashboardCache"]["history"]
            .as_array()
            .expect("history stays an array");
        assert_eq!(
            dropped + kept.len(),
            sample_count,
            "kept + dropped must account for every sample"
        );
        // The NEWEST samples survive: the last original sample is the last
        // kept one.
        assert_eq!(
            kept.last().and_then(|s| s.get("fetchedAt")),
            Some(&serde_json::json!(format!(
                "2026-09-08T00:00:{:02}Z",
                sample_count - 1
            ))),
            "the newest sample must be the last survivor"
        );
    }

    /// Issue #551, boundary regression (review feedback): the budget math
    /// must account for array separators and the dropped-count marker, so a
    /// response only slightly over budget is fixed by trimming history — it
    /// must NOT collapse to the whole-response stub. `padding=1407` is the
    /// exact byte boundary where separator-blind arithmetic keeps every
    /// sample and then still lands over budget; the others straddle it.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn bounded_metrics_response_trims_history_instead_of_collapsing_near_the_boundary() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        for padding in [1405usize, 1407, 1455, 1500] {
            let samples: Vec<serde_json::Value> = (0..720)
                .map(|index| {
                    serde_json::json!({
                        "fetchedAt": format!("2026-09-08T00:00:{index:02}Z"),
                        "padding": "x".repeat(padding),
                    })
                })
                .collect();
            let response = serde_json::json!({
                "activeRooms": 1,
                "dashboardCache": { "history": samples },
            });
            let original_size = serde_json::to_vec(&response)
                .expect("a constructed value always serializes")
                .len();
            let bounded = bounded_metrics_response(&server, response);
            let bounded_size = serde_json::to_vec(&bounded)
                .expect("a constructed value always serializes")
                .len();
            assert!(
                bounded_size <= METRICS_RESPONSE_MAX_BYTES,
                "padding={padding}: bounded response must respect the budget"
            );
            if original_size <= METRICS_RESPONSE_MAX_BYTES {
                assert_eq!(
                    bounded_size, original_size,
                    "padding={padding}: an under-budget response must pass through"
                );
                continue;
            }
            assert_eq!(
                bounded["truncated"],
                serde_json::Value::Null,
                "padding={padding}: a trimmable response must not collapse to the stub"
            );
            assert_eq!(
                bounded["activeRooms"],
                serde_json::json!(1),
                "padding={padding}: the current view must survive history trimming"
            );
            assert_eq!(
                bounded["dashboardCache"]["historyTruncated"],
                serde_json::Value::Bool(true),
                "padding={padding}: the trim must be marked"
            );
            let dropped = bounded["dashboardCache"]["historySamplesDropped"]
                .as_u64()
                .and_then(|dropped| usize::try_from(dropped).ok())
                .expect("dropped count must be a number");
            let kept = bounded["dashboardCache"]["history"]
                .as_array()
                .expect("history stays an array")
                .len();
            assert_eq!(
                dropped + kept,
                720,
                "padding={padding}: kept + dropped must account for every sample"
            );
            assert!(kept > 0, "padding={padding}: newest samples must survive");
        }
    }

    /// Issue #551: a response that stays oversized even without history (a
    /// pathologically large non-history field) is replaced by the fail-visible
    /// marker.
    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn bounded_metrics_response_replaces_still_oversized_responses_with_marker() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        let response = serde_json::json!({
            // The current-view maps are NOT history: dropping history cannot
            // shrink them, so the response stays oversized.
            "roomsByGame": { "game": "x".repeat(2 * METRICS_RESPONSE_MAX_BYTES) },
            "dashboardCache": {
                "history": [ { "fetchedAt": "2026-09-08T00:00:00Z" } ],
            },
        });

        let bounded = bounded_metrics_response(&server, response);
        assert_eq!(bounded["truncated"], serde_json::Value::Bool(true));
        let reported = bounded["sizeBytes"]
            .as_u64()
            .expect("size must be a number");
        assert!(
            reported > METRICS_RESPONSE_MAX_BYTES as u64,
            "the marker must report the measured (over-budget) size it replaces, got {reported}"
        );
        assert_eq!(
            bounded["capBytes"],
            serde_json::json!(METRICS_RESPONSE_MAX_BYTES)
        );
        let bounded_size = serde_json::to_vec(&bounded)
            .expect("a constructed value always serializes")
            .len();
        assert!(
            bounded_size <= METRICS_RESPONSE_MAX_BYTES,
            "the replacement marker must itself respect the budget"
        );
    }

    /// Data-driven: a map within the entry cap passes through unchanged; a
    /// larger map keeps the lexicographically first names (deterministic
    /// across requests) and reports that entries were dropped.
    #[test]
    fn bounded_game_name_map_keeps_deterministic_prefix_and_reports_truncation() {
        let small: serde_json::Map<String, serde_json::Value> = [("b", 1), ("a", 2)]
            .into_iter()
            .map(|(name, rooms)| (name.to_string(), serde_json::json!(rooms)))
            .collect();
        let (bounded, truncated) = bounded_game_name_map(small.clone());
        assert!(!truncated);
        assert_eq!(bounded, small, "a map within the cap must be unchanged");

        let oversized: serde_json::Map<String, serde_json::Value> = (0
            ..(METRICS_GAME_MAP_ENTRY_CAP + 1))
            .map(|index| {
                let name = format!("game-{index:04}");
                (name, serde_json::json!(index))
            })
            .collect();
        let (bounded, truncated) = bounded_game_name_map(oversized);
        assert!(truncated, "an over-cap map must report truncation");
        assert_eq!(bounded.len(), METRICS_GAME_MAP_ENTRY_CAP);
        assert_eq!(
            bounded.get("game-0000"),
            Some(&serde_json::json!(0)),
            "the lexicographic prefix must survive"
        );
        assert!(
            !bounded.contains_key(&format!("game-{:04}", METRICS_GAME_MAP_ENTRY_CAP)),
            "entries beyond the cap must be dropped"
        );
    }

    fn reference_game_name_prefix(
        mut map: serde_json::Map<String, serde_json::Value>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut names: Vec<String> = map.keys().cloned().collect();
        names.sort_unstable();
        names
            .into_iter()
            .take(METRICS_GAME_MAP_ENTRY_CAP)
            .filter_map(|name| map.remove(&name).map(|value| (name, value)))
            .collect()
    }

    #[test]
    fn game_name_prefix_matches_sorted_reference_for_unicode_and_large_values() {
        for count in [0, 1, 255, 256, 257, 1024] {
            let map: serde_json::Map<String, serde_json::Value> = (0..count)
                .rev()
                .map(|index| {
                    (
                        format!("{}-{index:05}\n", ["鱼", "é", "", "a", "\\"][index % 5]),
                        serde_json::json!({"index": index, "payload": "x".repeat(index % 32)}),
                    )
                })
                .collect();
            let expected = reference_game_name_prefix(map.clone());
            let (actual, truncated) = bounded_game_name_map(map);
            assert_eq!(actual, expected, "count={count}");
            assert_eq!(truncated, count > METRICS_GAME_MAP_ENTRY_CAP);
        }
    }

    #[test]
    #[ignore = "isolated game-name truncation memory profile; run in a fresh process"]
    fn game_name_truncation_memory_profile() {
        let map: serde_json::Map<String, serde_json::Value> = (0..50_000)
            .rev()
            .map(|index| {
                (
                    format!("{index:08}-{}", "鱼".repeat(340)),
                    serde_json::json!(index),
                )
            })
            .collect();
        let started = std::time::Instant::now();
        let bounded = if std::env::var_os("METRICS_NAME_PREFIX_BASELINE").is_some() {
            reference_game_name_prefix(map)
        } else {
            bounded_game_name_map(map).0
        };
        assert_eq!(bounded.len(), METRICS_GAME_MAP_ENTRY_CAP);
        for (index, (name, value)) in bounded.iter().enumerate() {
            assert_eq!(name, &format!("{index:08}-{}", "鱼".repeat(340)));
            assert_eq!(value, &serde_json::json!(index));
        }
        println!(
            "GAME_NAME_PREFIX_PROFILE elapsed_us={}",
            started.elapsed().as_micros()
        );
        std::hint::black_box(bounded);
    }

    /// `bound_response_game_map` must replace the named field in place, add
    /// the `Truncated` marker only when entries were dropped, and leave
    /// unrelated response fields untouched.
    #[test]
    fn bound_response_game_map_trims_field_and_sets_marker_only_when_truncated() {
        let small_map = serde_json::json!({ "game": 1 });
        let mut response = serde_json::json!({
            "roomsByGame": small_map,
            "gamePercentiles": small_map,
            "activeRooms": 3,
        });
        let log = RejectionLogThrottle::new();
        bound_response_game_map(
            &mut response,
            "roomsByGame",
            "roomsByGameTruncated",
            "roomsByGame map truncated",
            &log,
        );
        bound_response_game_map(
            &mut response,
            "gamePercentiles",
            "gamePercentilesTruncated",
            "gamePercentiles map truncated",
            &log,
        );
        assert_eq!(response["roomsByGame"], small_map);
        assert_eq!(response["gamePercentiles"], small_map);
        assert!(response.get("roomsByGameTruncated").is_none());
        assert!(response.get("gamePercentilesTruncated").is_none());
        assert_eq!(response["activeRooms"], 3, "unrelated fields are untouched");

        let oversized: serde_json::Map<String, serde_json::Value> = (0
            ..(METRICS_GAME_MAP_ENTRY_CAP + 1))
            .map(|index| (format!("game-{index:04}"), serde_json::json!(index)))
            .collect();
        let mut response = serde_json::json!({ "roomsByGame": oversized });
        bound_response_game_map(
            &mut response,
            "roomsByGame",
            "roomsByGameTruncated",
            "roomsByGame map truncated",
            &log,
        );
        assert_eq!(
            response["roomsByGame"]
                .as_object()
                .map(serde_json::Map::len),
            Some(METRICS_GAME_MAP_ENTRY_CAP)
        );
        assert_eq!(
            response["roomsByGameTruncated"],
            serde_json::Value::Bool(true)
        );
    }

    /// Data-driven, sleep-free: the throttle emits the first rejection,
    /// suppresses everything inside the quiet period (counting the
    /// suppressions), then summarizes them at the next boundary and starts a
    /// fresh quiet period.
    #[test]
    fn rejection_log_throttle_emits_first_and_window_summaries() {
        let throttle = RejectionLogThrottle::new();
        let start = Instant::now();
        let step = REJECTION_LOG_MIN_INTERVAL / 4;

        assert_eq!(
            throttle.record_at("token rejected", start),
            Some(RejectionLogEmission::First {
                reason: "token rejected"
            }),
            "the first rejection is always emitted"
        );

        // Three suppressed rejections inside the quiet period...
        for offset in [1 * step, 2 * step, 3 * step] {
            assert_eq!(
                throttle.record_at("token rejected", start + offset),
                None,
                "rejections inside the quiet period must be suppressed"
            );
        }

        // ...then the boundary emission carries their count.
        let boundary = start + REJECTION_LOG_MIN_INTERVAL;
        assert_eq!(
            throttle.record_at("missing Authorization header", boundary),
            Some(RejectionLogEmission::WithSuppressedCount {
                reason: "missing Authorization header",
                suppressed: 3
            })
        );

        // The quiet period restarts after a summary emission; an immediate
        // repeat is suppressed again rather than double-counted.
        assert_eq!(
            throttle.record_at("token rejected", boundary + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            throttle.record_at("token rejected", boundary + REJECTION_LOG_MIN_INTERVAL),
            Some(RejectionLogEmission::WithSuppressedCount {
                reason: "token rejected",
                suppressed: 1
            })
        );
    }

    async fn build_metrics_test_server(config: ServerConfig) -> Arc<EnhancedGameServer> {
        build_metrics_test_server_with_metrics_config(
            config,
            crate::config::MetricsConfig::default(),
        )
        .await
    }

    async fn build_metrics_test_server_with_metrics_config(
        mut config: ServerConfig,
        metrics_config: crate::config::MetricsConfig,
    ) -> Arc<EnhancedGameServer> {
        config.require_metrics_auth = true;
        EnhancedGameServer::new(
            config,
            crate::config::ProtocolConfig::default(),
            crate::config::RelayTypeConfig::default(),
            crate::config::SessionConfig::default(),
            crate::config::TurnConfig::default(),
            DatabaseConfig::InMemory,
            metrics_config,
            crate::config::CoordinationConfig::default(),
            crate::config::TransportSecurityConfig::default(),
            Vec::new(),
        )
        .await
        .expect("create test server")
    }

    #[tokio::test(start_paused = true)]
    #[cfg_attr(miri, ignore)]
    async fn metrics_history_records_connection_and_room_creation_fields() {
        let server = build_metrics_test_server_with_metrics_config(
            ServerConfig {
                metrics_auth_token: Some("test-metrics-token".to_string()),
                ..ServerConfig::default()
            },
            crate::config::MetricsConfig {
                dashboard_cache_refresh_interval_secs: 1,
                dashboard_cache_ttl_secs: 1,
                dashboard_cache_history_window_secs: 1,
                dashboard_cache_history_fields: vec![
                    crate::config::DashboardHistoryField::ActiveConnections,
                    crate::config::DashboardHistoryField::RoomsCreated,
                ],
            },
        )
        .await;
        server.metrics().increment_connections();
        server.metrics().increment_rooms_created();

        let mut sampled = false;
        for _ in 0..1000 {
            let view = server.dashboard_metrics_view().await;
            if view
                .history
                .last()
                .and_then(|entry| entry.active_connections)
                == Some(1)
            {
                sampled = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            sampled,
            "the cache must record a history sample with the connection field"
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            "Bearer test-metrics-token"
                .parse()
                .expect("static header value"),
        );
        let response = metrics_handler(
            headers,
            State(Arc::clone(&server)),
            axum::extract::Query(MetricsQuery {
                include_snapshot: false,
            }),
        )
        .await
        .expect("metrics handler responds")
        .0;
        let sample = &response["dashboardCache"]["history"][0];
        assert_eq!(sample["activeConnections"], serde_json::json!(1));
        assert_eq!(sample["roomsCreated"], serde_json::json!(1));
        assert_eq!(sample["activeRooms"], serde_json::Value::Null);
        assert_eq!(sample["roomsByGame"], serde_json::Value::Null);
        assert_eq!(sample["playerPercentiles"], serde_json::Value::Null);
        assert_eq!(sample["gamePercentiles"], serde_json::Value::Null);
    }

    /// A room row with every variable-length field at a realistic maximum,
    /// for sizing the session-record response caps.
    fn worst_case_session_room() -> crate::protocol::Room {
        crate::protocol::Room {
            id: uuid::Uuid::new_v4(),
            code: "C".repeat(64),
            game_name: "G".repeat(64),
            max_players: u8::MAX,
            supports_authority: true,
            players: std::collections::HashMap::new(),
            authority_player: None,
            lobby_state: crate::protocol::LobbyState::Waiting,
            ready_players: Vec::new(),
            lobby_started_at: None,
            game_finalized_at: None,
            relay_type: "mesh".to_string(),
            region_id: "R".repeat(64),
            application_id: Some(uuid::Uuid::new_v4()),
            created_at: jiff::Timestamp::now(),
            last_activity: jiff::Timestamp::now(),
            spectators: std::collections::HashMap::new(),
            max_spectators: None,
            password: None,
            banned_players: std::collections::HashSet::new(),
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_metrics_auth_missing_header_rejected() {
        let server = build_metrics_test_server(ServerConfig::default()).await;
        let headers = HeaderMap::new();
        assert_eq!(
            enforce_metrics_auth(&headers, server.as_ref())
                .await
                .unwrap_err(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_metrics_auth_accepts_static_token() {
        let config = ServerConfig {
            metrics_auth_token: Some("shared-token".to_string()),
            ..ServerConfig::default()
        };
        let server = build_metrics_test_server(config).await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            "Bearer shared-token".parse().expect("header parse failed"),
        );

        assert!(enforce_metrics_auth(&headers, server.as_ref())
            .await
            .is_ok());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_metrics_auth_wrong_token_rejected() {
        let config = ServerConfig {
            metrics_auth_token: Some("correct-token".to_string()),
            ..ServerConfig::default()
        };
        let server = build_metrics_test_server(config).await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            "Bearer wrong-token".parse().expect("header parse failed"),
        );

        assert_eq!(
            enforce_metrics_auth(&headers, server.as_ref())
                .await
                .unwrap_err(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_metrics_auth_invalid_scheme_rejected() {
        let config = ServerConfig {
            metrics_auth_token: Some("some-token".to_string()),
            ..ServerConfig::default()
        };
        let server = build_metrics_test_server(config).await;

        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            "Basic some-token".parse().expect("header parse failed"),
        );

        assert_eq!(
            enforce_metrics_auth(&headers, server.as_ref())
                .await
                .unwrap_err(),
            StatusCode::UNAUTHORIZED
        );
    }
}
