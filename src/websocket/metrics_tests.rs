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

    let oversized: serde_json::Map<String, serde_json::Value> = (0..(METRICS_GAME_MAP_ENTRY_CAP
        + 1))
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

    let oversized: serde_json::Map<String, serde_json::Value> = (0..(METRICS_GAME_MAP_ENTRY_CAP
        + 1))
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
    build_metrics_test_server_with_metrics_config(config, crate::config::MetricsConfig::default())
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
