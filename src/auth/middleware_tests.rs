use super::*;
use std::net::{Ipv4Addr, Ipv6Addr};

/// Default resolution source for tests not exercising the per-source
/// dimension; distinct sources are spelled out where it matters.
const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// A second fixed source distinct from every [`source_for`] index.
const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));

/// Deterministic distinct source addresses (TEST-NET-2), index 0 = .1.
fn source_for(index: usize) -> IpAddr {
    let octet = u8::try_from(index + 1).expect("test source index fits u8");
    IpAddr::V4(Ipv4Addr::new(198, 51, 100, octet))
}

fn distinct_sources(n: usize) -> Vec<IpAddr> {
    (0..n).map(source_for).collect()
}

fn sample_entries() -> Vec<AppRegistrationEntry> {
    vec![
        AppRegistrationEntry {
            app_id: "game-1".to_string(),
            app_name: "Test Game".to_string(),
            max_rooms: Some(50),
            max_players_per_room: Some(8),
            rate_limit_per_minute: Some(60),
            max_relay_bytes: None,
            require_connect_token: None,
        },
        AppRegistrationEntry {
            app_id: "game-2".to_string(),
            app_name: "Another Game".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
        },
    ]
}

#[tokio::test]
async fn disabled_middleware_always_succeeds() {
    let mw = AppIdAllowlist::disabled();
    let result = mw.resolve_app_id("anything", LOCALHOST).await;
    assert!(result.is_ok());
    let info = result.unwrap();
    assert_eq!(info.name, "default");
}

/// The per-app relay budget override (#530) resolves from the allowlist
/// entry into the connection's [`AppContext`]; an entry without an
/// override — and every open-policy context — resolves with `None` so
/// those senders keep the server-wide budget.
#[tokio::test]
async fn relay_budget_override_resolves_into_the_app_context() {
    let tiered = AppRegistrationEntry {
        app_id: "tiered-game".to_string(),
        app_name: "Tiered Game".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: Some(4096),
        require_connect_token: None,
    };
    let untiered = AppRegistrationEntry {
        app_id: "game-1".to_string(),
        app_name: "Test Game".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: None,
        require_connect_token: None,
    };

    let mw = AppIdAllowlist::new(vec![tiered, untiered]).expect("unique app IDs");
    let resolved = mw
        .resolve_app_id("tiered-game", LOCALHOST)
        .await
        .expect("tiered app is configured");
    assert_eq!(resolved.max_relay_bytes, Some(4096));

    let resolved = mw
        .resolve_app_id("game-1", LOCALHOST)
        .await
        .expect("untiered app is configured");
    assert_eq!(resolved.max_relay_bytes, None);

    let open = AppIdAllowlist::disabled();
    let resolved = open
        .resolve_app_id("tiered-game", LOCALHOST)
        .await
        .expect("open policy accepts any log-safe ID");
    assert_eq!(
        resolved.max_relay_bytes, None,
        "open-mode contexts never carry an override: the label is spoofable"
    );
}

/// The per-app tenant-credential override (#574) resolves from the
/// allowlist entry into the connection's [`AppContext`]; an entry
/// without a flag — and every open-policy context — resolves with
/// `None` so those applications inherit the server-global
/// `security.connect_token.required` default.
#[tokio::test]
async fn per_app_require_connect_token_projects_into_the_context() {
    let gated = AppRegistrationEntry {
        app_id: "gated-game".to_string(),
        app_name: "Gated Game".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: None,
        require_connect_token: Some(true),
    };
    let exempt = AppRegistrationEntry {
        app_id: "exempt-game".to_string(),
        app_name: "Exempt Game".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: None,
        require_connect_token: Some(false),
    };
    let inheriting = AppRegistrationEntry {
        app_id: "game-1".to_string(),
        app_name: "Test Game".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: None,
        require_connect_token: None,
    };

    let mw = AppIdAllowlist::new(vec![gated, exempt, inheriting]).expect("unique app IDs");
    let resolved = mw.resolve_app_id("gated-game", LOCALHOST).await.unwrap();
    assert_eq!(resolved.require_connect_token, Some(true));
    let resolved = mw.resolve_app_id("exempt-game", LOCALHOST).await.unwrap();
    assert_eq!(resolved.require_connect_token, Some(false));
    let resolved = mw.resolve_app_id("game-1", LOCALHOST).await.unwrap();
    assert_eq!(resolved.require_connect_token, None);

    let open = AppIdAllowlist::disabled();
    let resolved = open.resolve_app_id("gated-game", LOCALHOST).await.unwrap();
    assert_eq!(
        resolved.require_connect_token, None,
        "open-mode contexts never carry a per-app requirement: the label is spoofable"
    );
}

/// Data-driven: app IDs that could forge or bloat operator-facing log
/// lines are rejected in BOTH policy modes, while ordinary IDs (including
/// spaces, unicode, and every allowlisted ID) keep resolving.
#[tokio::test]
async fn unloggable_app_ids_are_rejected_before_any_policy_evaluation() {
    let over_limit = "a".repeat(MAX_APP_ID_LENGTH + 1);
    let at_limit = "a".repeat(MAX_APP_ID_LENGTH);
    let rejected: &[&str] = &[
        "game\n2026-01-01 WARN forged log line", // newline injection
        "\u{1b}[31mred\u{1b}[0m",                // ANSI escape injection
        "id\u{7f}",                              // DEL
        "id\u{9}tab",                            // C0 tab
        "\u{85}",                                // C1 next line
        over_limit.as_str(),                     // unbounded log amplification
    ];
    for app_id in rejected {
        let open = AppIdAllowlist::disabled();
        assert!(
            matches!(
                open.resolve_app_id(app_id, LOCALHOST).await,
                Err(AuthError::InvalidAppId)
            ),
            "open policy must reject {app_id:?}"
        );
        // The constructor fails fast on the same gate, so a misconfigured
        // entry can never silently fail every later handshake.
        let constructed = AppIdAllowlist::new(vec![AppRegistrationEntry {
            app_id: (*app_id).to_string(),
            app_name: "Configured".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: None,
            max_relay_bytes: None,
            require_connect_token: None,
        }]);
        assert!(
            matches!(constructed, Err(AuthError::InvalidAppId)),
            "constructor must reject {app_id:?}"
        );
    }

    let accepted: &[&str] = &["anything", "my-game/v1.2", &at_limit, "café-ünïcode"];
    for app_id in accepted {
        let open = AppIdAllowlist::disabled();
        assert!(
            open.resolve_app_id(app_id, LOCALHOST).await.is_ok(),
            "open policy must accept {app_id:?}"
        );
    }
}

#[test]
fn rate_limited_middleware_can_be_constructed_without_a_runtime() {
    let middleware = AppIdAllowlist::new(sample_entries()).expect("unique app IDs");
    assert!(middleware.enforce);
}

#[test]
fn duplicate_public_app_ids_are_rejected_by_the_policy_constructor() {
    let mut entries = sample_entries();
    entries.push(AppRegistrationEntry {
        app_id: "game-1".to_string(),
        app_name: "Conflicting Game".to_string(),
        max_rooms: Some(999),
        max_players_per_room: None,
        rate_limit_per_minute: Some(1),
        max_relay_bytes: None,
        require_connect_token: None,
    });

    assert!(matches!(
        AppIdAllowlist::new(entries),
        Err(AuthError::DuplicateAppId)
    ));
}

#[tokio::test]
async fn valid_app_id_returns_info() {
    let mw = AppIdAllowlist::new(sample_entries()).expect("unique app IDs");
    let result = mw.resolve_app_id("game-1", LOCALHOST).await;
    assert!(result.is_ok());
    let info = result.unwrap();
    assert_eq!(info.name, "Test Game");
    assert_eq!(info.max_rooms, Some(50));
    assert_eq!(info.max_players_per_room, Some(8));
    assert_eq!(info.rate_limit_per_minute, Some(60));
}

#[tokio::test]
async fn invalid_app_id_returns_error() {
    let mw = AppIdAllowlist::new(sample_entries()).expect("unique app IDs");
    let result = mw.resolve_app_id("nonexistent", LOCALHOST).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), AuthError::InvalidAppId));
}

#[tokio::test]
async fn public_app_id_is_replayable_and_resolves_the_same_context() {
    let mw = AppIdAllowlist::new(sample_entries()).expect("unique app IDs");
    let first = mw.resolve_app_id("game-1", LOCALHOST).await.unwrap();
    let replay = mw.resolve_app_id("game-1", LOCALHOST).await.unwrap();
    assert_eq!(first.id, replay.id);
    assert_eq!(first.name, replay.name);
}

#[tokio::test]
async fn rate_limit_enforced_on_resolve_app_id() {
    let entries = vec![AppRegistrationEntry {
        app_id: "limited".to_string(),
        app_name: "Limited App".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: Some(3),
        max_relay_bytes: None,
        require_connect_token: None,
    }];
    let mw = AppIdAllowlist::new(entries).expect("unique app IDs");

    // Three distinct sources exhaust the application-wide ceiling of 3
    // (each spends 1 of its own 3/2→1-per-source share).
    for source in distinct_sources(3) {
        assert!(mw.resolve_app_id("limited", source).await.is_ok());
    }
    // The 4th source is rejected by the app ceiling.
    let result = mw.resolve_app_id("limited", OTHER).await;
    assert!(matches!(result.unwrap_err(), AuthError::RateLimitExceeded));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raced_app_ceiling_rejection_preserves_the_losing_sources_retry_budget() {
    let mut entries = sample_entries();
    entries.truncate(1);
    entries[0].rate_limit_per_minute = Some(2);
    let mut mw = AppIdAllowlist::new(entries).expect("valid allowlist");
    let origin = Instant::now();
    mw.enforce_rate_limits_at("game-1", source_for(0), 2, origin)
        .expect("initial application stamp");

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = std::sync::Mutex::new(release_rx);
    let first = AtomicBool::new(true);
    mw.rate_limit_commit_hook = Some(Arc::new(move || {
        if first.swap(false, Ordering::AcqRel) {
            entered_tx.send(()).expect("announce decision seam");
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .expect("release decision seam");
        }
    }));
    let mw = Arc::new(mw);
    let first_mw = Arc::clone(&mw);
    let now = origin + Duration::from_secs(59);
    let runtime = tokio::runtime::Handle::current();
    let pending = std::thread::spawn(move || {
        runtime.block_on(first_mw.resolve_app_id_at("game-1", source_for(1), now))
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first decision reached seam");
    let competing = mw.resolve_app_id_at("game-1", source_for(2), now).await;
    release_tx.send(()).expect("release first decision");
    let pending = pending.join().expect("first decision returned");
    assert_eq!(
        usize::from(pending.is_ok()) + usize::from(competing.is_ok()),
        1
    );
    for (source, outcome) in [(source_for(1), pending), (source_for(2), competing)] {
        let source_charge = mw.rate_limiter.source_window_len("game-1", source);
        if outcome.is_err() {
            assert!(matches!(outcome, Err(AuthError::RateLimitExceeded)));
            mw.resolve_app_id_at("game-1", source, origin + Duration::from_secs(60))
                .await
                .expect("the losing source can retry when the oldest app stamp expires");
        }
        assert_eq!(
            source_charge,
            usize::from(outcome.is_ok()),
            "a rejected source must retain its complete retry budget"
        );
    }
}

/// The split-budget contract (issue #502), data-driven over configured
/// app ceilings: each source may spend at most its share (half the app
/// budget, min 1) per window, total admissions never exceed the app
/// ceiling, and — the lockout-amplification fix — rejected requests
/// consume no application-wide budget, so one source can never lock the
/// app out alone. The window boundary itself is pinned at the limiter
/// layer (`window_admits_up_to_limit_then_expires_at_the_inclusive_boundary`).
#[tokio::test]
async fn per_source_share_caps_one_source_while_the_app_ceiling_conserves_the_budget() {
    // (configured app limit, [source indices]: one designated abuser "a",
    // then enough distinct sources to potentially fill the app window)
    for limit in [2u32, 3, 4, 5, 9, 60] {
        let entries = vec![AppRegistrationEntry {
            app_id: "limited".to_string(),
            app_name: "Limited App".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: Some(limit),
            max_relay_bytes: None,
            require_connect_token: None,
        }];
        let mw = AppIdAllowlist::new(entries).expect("unique app IDs");
        let abuser = source_for(0);
        let share = source_rate_limit(limit);

        // The abuser spends exactly its share, then is rejected.
        for i in 0..share {
            assert!(
                mw.resolve_app_id("limited", abuser).await.is_ok(),
                "limit {limit}: abuser request {i}/{share} must be admitted"
            );
        }
        assert!(
            matches!(
                mw.resolve_app_id("limited", abuser).await,
                Err(AuthError::RateLimitExceeded)
            ),
            "limit {limit}: abuser past its share of {share} must be rejected"
        );

        // Every abuser rejection consumed no application-wide budget: the
        // remaining distinct sources can still spend the untouched rest.
        let remaining = limit - share;
        for i in 0..remaining {
            let source = source_for(i as usize + 1);
            assert!(
                mw.resolve_app_id("limited", source).await.is_ok(),
                "limit {limit}: source {i} of the remaining {remaining} must be admitted \
                     despite the exhausted abuser"
            );
        }

        // Budget conservation: total admissions across ALL sources equal
        // exactly the configured ceiling, and any further source is
        // rejected by the app window.
        let overflow = source_for(remaining as usize + 1);
        assert!(
            matches!(
                mw.resolve_app_id("limited", overflow).await,
                Err(AuthError::RateLimitExceeded)
            ),
            "limit {limit}: the app ceiling must reject once {limit} admissions are spent"
        );

        assert_eq!(
            mw.rate_limiter.source_window_len("limited", overflow),
            0,
            "limit {limit}: an app-rejected handshake must not create the source window"
        );
        let abuser_stamps_before = mw.rate_limiter.source_window_len("limited", source_for(0));
        for _ in 0..3 {
            assert!(matches!(
                mw.resolve_app_id("limited", source_for(0)).await,
                Err(AuthError::RateLimitExceeded)
            ));
        }
        assert_eq!(
            mw.rate_limiter.source_window_len("limited", source_for(0)),
            abuser_stamps_before,
            "limit {limit}: rejected retries must not stamp the source window"
        );
    }
}

/// Exhausting one source share leaves other sources and apps available.
#[tokio::test]
async fn source_and_app_windows_are_independent_and_alias_free() {
    let entries = vec![
        AppRegistrationEntry {
            app_id: "limited".to_string(),
            app_name: "Limited App".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: Some(4),
            max_relay_bytes: None,
            require_connect_token: None,
        },
        AppRegistrationEntry {
            app_id: "other".to_string(),
            app_name: "Other App".to_string(),
            max_rooms: None,
            max_players_per_room: None,
            rate_limit_per_minute: Some(2),
            max_relay_bytes: None,
            require_connect_token: None,
        },
    ];
    let mw = AppIdAllowlist::new(entries).expect("unique app IDs");

    // One source exhausts its share (4/2 → 2) for `limited`.
    assert!(mw.resolve_app_id("limited", LOCALHOST).await.is_ok());
    assert!(mw.resolve_app_id("limited", LOCALHOST).await.is_ok());
    assert!(matches!(
        mw.resolve_app_id("limited", LOCALHOST).await,
        Err(AuthError::RateLimitExceeded)
    ));

    // A different source of the same app is unaffected (app ceiling 4 has
    // room for it).
    assert!(mw.resolve_app_id("limited", OTHER).await.is_ok());
    // The same exhausted source on a DIFFERENT app is unaffected.
    assert!(mw.resolve_app_id("other", LOCALHOST).await.is_ok());
    // IPv6 sources key their own windows too (app still has headroom).
    assert!(mw
        .resolve_app_id("limited", IpAddr::V6(Ipv6Addr::LOCALHOST))
        .await
        .is_ok());
}

#[tokio::test]
async fn rate_limit_rejection_updates_server_metrics() {
    let entries = vec![AppRegistrationEntry {
        app_id: "limited".to_string(),
        app_name: "Limited App".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: Some(1),
        max_relay_bytes: None,
        require_connect_token: None,
    }];
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let mw = AppIdAllowlist::with_metrics(entries, metrics.clone()).expect("unique app IDs");

    assert!(mw.resolve_app_id("limited", LOCALHOST).await.is_ok());
    assert!(matches!(
        mw.resolve_app_id("limited", LOCALHOST).await,
        Err(AuthError::RateLimitExceeded)
    ));

    let snapshot = metrics.snapshot().await.rate_limiting;
    assert_eq!(snapshot.rate_limit_rejections, 1);
    assert_eq!(snapshot.auth_rejections, 1);
    assert_eq!(snapshot.room_creation_rejections, 0);
}

/// Pins the advertised-vs-enforced pairing for a default-limit app: the
/// `Authenticated.rate_limits` projection advertises the default
/// 1000/min, while enforcement stays off — omitting
/// `rate_limit_per_minute` is the "unlimited" configuration. Both halves
/// of that contract are pinned together so a future change to either
/// side must consciously update this test.
#[tokio::test]
async fn default_limit_app_advertises_projection_but_enforces_nothing() {
    let entries = vec![AppRegistrationEntry {
        app_id: "unlimited".to_string(),
        app_name: "Unlimited App".to_string(),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute: None,
        max_relay_bytes: None,
        require_connect_token: None,
    }];
    let mw = AppIdAllowlist::new(entries).expect("unique app IDs");

    let info = mw.resolve_app_id("unlimited", LOCALHOST).await.unwrap();
    assert_eq!(info.rate_limits.per_minute, DEFAULT_RATE_LIMIT_PER_MINUTE);
    assert_eq!(
        info.rate_limits.per_hour,
        DEFAULT_RATE_LIMIT_PER_MINUTE * 60
    );
    assert_eq!(
        info.rate_limits.per_day,
        DEFAULT_RATE_LIMIT_PER_MINUTE * 1440
    );
    assert_eq!(
        info.rate_limit_per_minute, None,
        "enforcement stays off for an entry without an explicit limit"
    );

    // More resolves than the advertised budget: none are limited.
    for _ in 0..(DEFAULT_RATE_LIMIT_PER_MINUTE + 4) {
        assert!(mw.resolve_app_id("unlimited", LOCALHOST).await.is_ok());
    }
}

#[tokio::test]
async fn deterministic_uuid_for_same_app_id() {
    let mw = AppIdAllowlist::new(sample_entries()).expect("unique app IDs");
    let info1 = mw.resolve_app_id("game-1", LOCALHOST).await.unwrap();
    let info2 = mw.resolve_app_id("game-1", LOCALHOST).await.unwrap();
    assert_eq!(info1.id, info2.id);
}

#[tokio::test]
async fn default_rate_limits_for_app_without_explicit_limit() {
    let mw = AppIdAllowlist::new(sample_entries()).expect("unique app IDs");
    let info = mw.resolve_app_id("game-2", LOCALHOST).await.unwrap();
    assert_eq!(info.rate_limits.per_minute, DEFAULT_RATE_LIMIT_PER_MINUTE);
}

/// Pins the issue-#518 open-policy UUID contract: a client-supplied label
/// never becomes the application UUID verbatim, not even a well-formed
/// UUID label. The UUID is derived under the open-policy namespace, so it
/// differs from both the sent value and the bare-label derivation used for
/// configured applications.
#[tokio::test]
async fn disabled_uuid_labeled_app_id_gets_namespaced_id() {
    let mw = AppIdAllowlist::disabled();
    let uuid_str = "550e8400-e29b-41d4-a716-446655440000";
    let info = mw.resolve_app_id(uuid_str, LOCALHOST).await.unwrap();
    assert_ne!(info.id.to_string(), uuid_str);
    assert_eq!(info.id, open_policy_app_uuid(uuid_str));
    assert_eq!(
        info.id,
        mw.resolve_app_id(uuid_str, OTHER).await.unwrap().id,
        "the derivation must not depend on the connection source"
    );
}

/// The open-policy namespace must keep open-mode application UUIDs
/// separate from configured-application UUIDs (issue #518): the
/// constructor derives a configured UUID from the bare label, so resolving
/// the same label in open mode must not yield that UUID, or an open-mode
/// client could forge a configured application's identity in per-app
/// metrics.
#[tokio::test]
async fn open_policy_uuids_are_namespaced_away_from_configured_uuids() {
    let open = AppIdAllowlist::disabled();
    for label in ["game-1", "550e8400-e29b-41d4-a716-446655440000", "my-game"] {
        let configured_id = deterministic_uuid(label);
        let open_id = open.resolve_app_id(label, LOCALHOST).await.unwrap().id;
        assert_ne!(
            configured_id, open_id,
            "open-mode UUID for {label:?} must be namespaced away from the configured UUID"
        );
    }
}

#[tokio::test]
async fn disabled_non_uuid_app_id_gets_deterministic_id() {
    let mw = AppIdAllowlist::disabled();
    let info1 = mw.resolve_app_id("my-game", LOCALHOST).await.unwrap();
    let info2 = mw.resolve_app_id("my-game", LOCALHOST).await.unwrap();
    assert_eq!(info1.id, info2.id);
}

fn entry(app_id: &str, rate_limit_per_minute: Option<u32>) -> AppRegistrationEntry {
    AppRegistrationEntry {
        app_id: app_id.to_string(),
        app_name: format!("App {app_id}"),
        max_rooms: None,
        max_players_per_room: None,
        rate_limit_per_minute,
        max_relay_bytes: None,
        require_connect_token: None,
    }
}

/// The issue-#522 reload contract: a successful reload atomically swaps
/// the configured set, reports the added/removed diff, keeps the same
/// UUID for a label that stays configured, and applies the new set to
/// every subsequent resolution.
#[tokio::test]
async fn reload_swaps_the_configured_set_and_reports_the_diff() {
    let mw = AppIdAllowlist::new(vec![entry("game-1", None), entry("game-2", None)])
        .expect("unique app IDs");

    let before = mw.resolve_app_id("game-2", LOCALHOST).await.unwrap();

    let outcome = mw
        .reload(vec![entry("game-2", None), entry("game-3", None)])
        .expect("valid replacement set");
    assert_eq!(outcome.added, ["game-3"]);
    assert_eq!(outcome.removed, ["game-1"]);
    assert!(outcome.applied);

    let after = mw.resolve_app_id("game-2", LOCALHOST).await.unwrap();
    assert_eq!(
        before.id, after.id,
        "a label that stays configured keeps its deterministic UUID across reloads"
    );
    assert_eq!(after.name, "App game-2");

    assert!(mw.resolve_app_id("game-3", LOCALHOST).await.is_ok());
    assert!(
        matches!(
            mw.resolve_app_id("game-1", LOCALHOST).await,
            Err(AuthError::InvalidAppId)
        ),
        "a removed app must stop resolving for new handshakes"
    );
}

/// A reload that fails the startup gate (duplicate or log-unsafe IDs) is
/// rejected whole: the previously configured set stays active and keeps
/// resolving, so a bad operator edit can never half-apply.
#[tokio::test]
async fn rejected_reload_keeps_the_previous_set_active() {
    let mw = AppIdAllowlist::new(vec![entry("game-1", None)]).expect("unique app IDs");

    for bad in [
        // Duplicate IDs inside the replacement set.
        vec![entry("game-2", None), entry("game-2", None)],
        // Log-unsafe ID the resolution gate could never accept.
        vec![entry("bad\nid", None)],
    ] {
        assert!(
            matches!(
                mw.reload(bad),
                Err(AuthError::DuplicateAppId | AuthError::InvalidAppId)
            ),
            "the replacement set must fail the startup gate"
        );
        assert!(
            mw.resolve_app_id("game-1", LOCALHOST).await.is_ok(),
            "the previous set must stay active after a rejected reload"
        );
        assert!(matches!(
            mw.resolve_app_id("game-2", LOCALHOST).await,
            Err(AuthError::InvalidAppId)
        ));
    }
}

/// A reload can introduce the FIRST rate-limited application after
/// startup: its budget must then be enforced live, not just advertised.
#[tokio::test]
async fn reload_can_introduce_rate_limit_enforcement_after_startup() {
    let mw = AppIdAllowlist::new(vec![entry("unlimited", None)]).expect("unique app IDs");

    let outcome = mw
        .reload(vec![entry("limited", Some(2))])
        .expect("valid replacement set");
    assert_eq!(outcome.added, ["limited"]);
    assert_eq!(outcome.removed, ["unlimited"]);

    // Per-source share of 2 is 1: the first handshake spends it, the
    // second is rejected by the source window, and the app window keeps
    // its remaining budget (issue-#502 conservation).
    assert!(mw.resolve_app_id("limited", LOCALHOST).await.is_ok());
    assert!(matches!(
        mw.resolve_app_id("limited", LOCALHOST).await,
        Err(AuthError::RateLimitExceeded)
    ));
    assert!(mw.resolve_app_id("limited", OTHER).await.is_ok());
}

/// Open-policy allowlists have no configured set to swap: a reload is a
/// reported no-op and resolution behavior is unchanged.
#[tokio::test]
async fn reload_in_open_mode_is_a_reported_noop() {
    let open = AppIdAllowlist::disabled();
    let outcome = open
        .reload(vec![entry("game-1", None)])
        .expect("open mode accepts the call");
    assert!(!outcome.applied);
    assert!(outcome.added.is_empty() && outcome.removed.is_empty());
    assert!(open.resolve_app_id("game-1", LOCALHOST).await.is_ok());
}

/// Concurrent handshakes through the full resolution seam conserve the
/// application ceiling and every source budget exactly:
/// 8 sources × 2 racing `Authenticate`s against a ceiling of 4 admit
/// exactly 4, and every one of the 12 rejections increments the auth
/// rejection metrics exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_handshakes_conserve_the_app_ceiling_and_count_every_rejection() {
    let metrics = Arc::new(crate::metrics::ServerMetrics::new());
    let mw = Arc::new(
        AppIdAllowlist::with_metrics(vec![entry("limited", Some(4))], metrics.clone())
            .expect("unique app IDs"),
    );
    let now = Instant::now();
    let sources = distinct_sources(8);
    let barrier = Arc::new(tokio::sync::Barrier::new(16));

    let mut tasks = Vec::with_capacity(16);
    for source in &sources {
        for _ in 0..2 {
            let mw = Arc::clone(&mw);
            let barrier = Arc::clone(&barrier);
            let source = *source;
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                mw.resolve_app_id_at("limited", source, now).await.is_ok()
            }));
        }
    }

    let mut admitted_per_source = HashMap::new();
    for (index, task) in tasks.into_iter().enumerate() {
        if task.await.expect("handshake task must not panic") {
            *admitted_per_source.entry(index / 2).or_insert(0u32) += 1;
        }
    }

    for (index, source) in sources.iter().enumerate() {
        assert_eq!(
            mw.rate_limiter.source_window_len("limited", *source),
            admitted_per_source.get(&index).copied().unwrap_or(0) as usize,
            "source {source}: rejected handshakes must not consume retry budget"
        );
    }

    let snapshot = metrics.snapshot().await.rate_limiting;
    assert_eq!(
        snapshot.rate_limit_rejections, 12,
        "every rejected handshake must be counted exactly once"
    );
    assert_eq!(
        snapshot.auth_rejections, 12,
        "the auth-rejection counter must match the rejected handshakes"
    );
    assert_eq!(
        admitted_per_source.values().sum::<u32>(),
        4,
        "the application ceiling must hold exactly under the commit race"
    );
    assert_eq!(
        mw.rate_limiter.window_len("limited"),
        4,
        "the app window must hold exactly the admitted stamps"
    );
}

fn assert_same_context(left: &AppContext, right: &AppContext) {
    assert_eq!(left.id, right.id);
    assert_eq!(left.name, right.name);
    assert_eq!(left.organization, right.organization);
    assert_eq!(left.max_rooms, right.max_rooms);
    assert_eq!(left.max_players_per_room, right.max_players_per_room);
    assert_eq!(left.rate_limit_per_minute, right.rate_limit_per_minute);
    assert_eq!(left.max_relay_bytes, right.max_relay_bytes);
    assert_eq!(left.require_connect_token, right.require_connect_token);
    assert_eq!(left.rate_limits.per_minute, right.rate_limits.per_minute);
    assert_eq!(left.rate_limits.per_hour, right.rate_limits.per_hour);
    assert_eq!(left.rate_limits.per_day, right.rate_limits.per_day);
}

#[test]
fn resolved_app_context_stays_compact() {
    assert!(
        std::mem::size_of::<ResolvedAppContext>() <= 24,
        "resolved app context grew past 24 bytes"
    );
}

#[tokio::test]
async fn compact_resolution_matches_public_context_for_open_and_allowlist() {
    let open = AppIdAllowlist::disabled();
    let compact = open
        .resolve_app_id_compact("open-room", LOCALHOST)
        .await
        .expect("open policy resolves");
    assert!(matches!(compact, ResolvedAppContext::Open { .. }));
    assert_same_context(
        &compact.to_app_context(),
        &open.resolve_app_id("open-room", LOCALHOST).await.unwrap(),
    );

    let mw = AppIdAllowlist::new(sample_entries()).expect("unique app IDs");
    let compact = mw
        .resolve_app_id_compact("game-2", LOCALHOST)
        .await
        .expect("allowlisted app resolves");
    assert!(matches!(compact, ResolvedAppContext::Shared(_)));
    assert_same_context(
        &compact.to_app_context(),
        &mw.resolve_app_id("game-2", LOCALHOST).await.unwrap(),
    );
}
