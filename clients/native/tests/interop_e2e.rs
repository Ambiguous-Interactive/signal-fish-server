//! True multi-process protocol v3 interop: the REAL `signal-fish-server`
//! binary (via `SIGNAL_FISH_SERVER_BIN`) + three REAL
//! `signal-fish-reference-native` client processes, talking over real TCP
//! (WebSocket signaling) and real UDP (loopback WebRTC: DTLS + SCTP data
//! channels). This is the end-to-end proof of the documented server-brokered
//! offer/answer/trickle-ICE producing live data channels, with the WebSocket
//! relay floor carrying GameData in the same session window as the live
//! WebRTC pairs (no relay/pair ordering is asserted; post-pair WebSocket
//! liveness is separately proven by the `peer_transport_status` fan-outs).
//!
//! # Scenarios
//!
//! 1. `mesh_n3_full_webrtc_session_with_live_relay_floor` — the headline:
//!    a 3-peer mesh room negotiates `mesh + webrtc`, the glare matrix over the
//!    three per-recipient plans is total + antisymmetric (smaller UUID offers,
//!    the deterministic offerer rule), all 6 directed pair endpoints connect,
//!    one message per channel crosses every ordered pair (12 receive events),
//!    every client reports `TransportStatus{webrtc,true}` and observes both
//!    peers' reports (`PeerTransportStatus` fan-out), and every client's
//!    `--relay-payload` GameData reaches the other two over the WebSocket in the
//!    same session window as the live pairs (no relay/pair ordering is asserted;
//!    the post-pair status fan-outs prove the WebSocket outlives pairing).
//! 2. `host_star_n3_webrtc` — a `host + webrtc` star: all plans name the same
//!    host (the creator: earliest joiner wins the election), clients offer to
//!    the host (host plan lists `initiate: false` peers), pairs exist ONLY
//!    along star edges (4 directed endpoints, no client<->client traffic),
//!    and the exchange completes in both directions on both channels.
//! 3. `mesh_n3_partial_ice_cripple_relay_fallback` — one member runs with
//!    `--cripple-ice` (no usable local candidates registered; candidate
//!    signals dropped both ways): the healthy pair still connects and exchanges on both channels,
//!    the crippled member resolves `TransportStatus{webrtc,false}` exactly
//!    once and engages the relay fallback, the asymmetric status fan-out is
//!    observed by everyone, and the relay floor carries every member's
//!    payload (the crippled one is fully served by the floor).
//! 4. `late_join_authoritative_replan_real_webrtc_n3` — a seat-holder departs
//!    a finalized 3-seat mesh room, vacating a seat; a new client then joins
//!    the running session (a late join into a finalized room with a free seat
//!    is a seat fill):
//!    `RoomJoined` reports `finalized`, then every v3 member receives a fresh
//!    authoritative `SessionPlan` with antisymmetric pairing roles, and all 3
//!    live pairs connect with the full
//!    12-message channel matrix. The joiner's `--relay-payload` probe is
//!    armed on ENTRY (the GameStarting trigger pre-dates the join) and
//!    reaches both incumbents, while the joiner itself observes zero
//!    replayed traffic (no peer statuses, no pre-join GameData).
//! 5. `mixed_v2_v3_n3_relay_floor_with_reference_client` — two v3 members
//!    plus one pure-v2 member (on `/v2/ws`) in a mesh-PREFERRING room: the v2
//!    member forces the relay floor, each v3 member receives an explicit
//!    Relay/Relay empty `SessionPlan`, the v2 member receives none, no
//!    signaling/WebRTC activity occurs, and the GameData relay matrix completes.
//! 6. `two_peer_mesh_exchanges_over_live_webrtc` — the cross-platform smoke
//!    cell: the smallest complete session (two clients) establishes a direct
//!    host path and exchanges one message on both data channels. The remote
//!    side may be peer-reflexive when an inbound check learns its endpoint
//!    before signaling registers the host candidate. The diagnostic reports
//!    the actual nominated type and address. With no STUN or TURN configured,
//!    that remains a direct path. CI runs this exact selector on Linux, Windows, and macOS.
//! 7. `departed_connected_peer_keeps_unreliable_exchange_debt` — withholds the
//!    unreliable half after both clients prove reliable exchange, terminates
//!    one connected peer, and proves the survivor fails closed with the
//!    departed peer's logical exchange debt still named.
//! 8. `ipv6_only_mesh_pair_exchanges_on_a_host_ipv6_path` — the only cell whose
//!    live path is IPv6. webrtc 0.21 turns each application-supplied UDP bind
//!    directly into a host candidate, so the bound family decides the
//!    negotiated family; every other cell leaves `--ip-family any`, and a
//!    dual-family host then selects IPv4 (verified: the same scenario with
//!    `any` selects `127.0.0.1`), leaving the IPv6 bind/candidate/socket-key
//!    branch unexercised by any live transport. Two members run with
//!    `--ip-family ipv6`, so only IPv6 host candidates can be advertised, and
//!    the nominated pair must be host to host or peer-reflexive over concrete IPv6 addresses with
//!    the exact exchange on both channel labels and no relay fallback.
//!    Signaling still runs over the harness server's IPv4 loopback listener,
//!    so the IPv6 claim is about the WebRTC data path (ICE, DTLS, SCTP). A
//!    runner without IPv6 loopback fails the cell; it is never skipped.
//! 9. `seat_fill_join_into_open_capacity_finalized_room_v2_relay_floor` — the
//!    `--max-players` capability (issue #451): the creator opens a 3-seat
//!    room with a 2-member ready barrier (`--peers 2 --max-players 3`), the
//!    room finalizes at 2/3 seats when the all-ready toggle lands, and a
//!    late joiner then fills the open seat of the RUNNING session with no
//!    prior departure. Every member is pure v2 on `/v2/ws`, so the cheapest
//!    lane (the relay floor) carries the whole proof: the joiner enters a
//!    `finalized` room, `GameStarting` is never re-broadcast, the incumbents'
//!    only post-start frames are the joiner's `PlayerJoined` (no corrective
//!    broadcast) and its relay payload — and crucially NO `Error` frame,
//!    guarding the issue #449 stale-latch class: a post-finalize `StartGame`
//!    re-issue would draw `INVALID_ROOM_STATE` and surface here.
//! 10. `opaque_rkyv_negotiation_relays_end_to_end_between_reference_clients`
//!     — the client half of the issue #627 opaque-encoding contract: with the
//!     server's `protocol.enable_rkyv_game_data` opt-in on, both reference
//!     clients negotiate `rkyv` in `Authenticate`, send their `--relay-payload`
//!     as raw binary frames, and receive the peer's payload in the strict v3
//!     envelope (surfaced base64-rendered with its encoding token). The relay
//!     floor carries the whole proof and both processes meet the standard
//!     success criteria, so opaque receipts count exactly as JSON ones. On the
//!     same server, a bounded follow-up wave proves a native JSON recipient
//!     consumes an exact unsupported-format report and advisory, then resumes
//!     on the opaque peer's universal JSON text carrier without leaked bytes.
//!
//! 11. `unsupported_opaque_requests_downgrade_to_json_and_relay_between_reference_clients`
//!     — default-server refusal of rkyv and protobuf requests. Each encoding
//!     runs two clients that consume one handshake notice, adopt JSON, and
//!     complete the exact relay exchange with v3 stamps.
//!
//! 12. `repeated_room_restore_rebaselines_missed_game_data_and_rotates_tokens`
//!     restores a native room twice after missed relay traffic.
//! 13. `active_room_restore_rebuilds_live_webrtc_before_exact_exchange`
//!     restores a native active room and rebuilds both live WebRTC channels.
//! 14. `room_restore_during_server_drain_fails_closed_with_bounded_exit`
//!     proves a real Unix shutdown drain refuses a held restore promptly.
//! 15. `relay_room_promotes_to_mesh_and_exchanges_on_live_webrtc` — the #1889
//!     acceptance cell: a v3 pair plus a pure-v2 member finalizes on the relay
//!     floor, the original sockets exchange relay inputs, the v2 member leaves,
//!     the surviving pair sends `PromoteToMesh`, both receive one fresh mesh
//!     generation with reciprocal offerers, and the new inputs cross real
//!     WebRTC data channels. Room and player identities stay unchanged.
//!
//! Scenarios are serialized behind a mutex (each spawns 3+ OS processes and
//! up to three concurrent WebRTC stacks; running them in parallel on small CI
//! runners invites scheduling flakes for zero extra coverage). Ports are
//! reserved per scenario, so serialization is a robustness choice, not a
//! correctness requirement.

mod harness;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, UdpSocket};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use harness::{
    advertised_candidates, event_tags, events_named, player_id_of, scenario_window, single_event,
    spawn_client, spawn_client_with_windows, spawn_server, spawn_server_with_extra_env, str_field,
    ClientProcess, ClientSpec, CLIENT_EXIT_TIMEOUT, EVENT_TIMEOUT,
};
use serde_json::{json, Value};
use signal_fish_reference_native::engine::{local_udp_addrs, EngineSettings, IpFamily};
use uuid::Uuid;

/// #1639: only the Godot profile's one-millisecond lifetime can abandon a
/// probe before transmission, so only it enables the confirmed-expiry
/// replacement. A regression here would silently drop the repair from every
/// late-join and exchange scenario.
#[test]
fn godot_exchange_enables_expired_probe_replacement() {
    fn args(spec: &ClientSpec<'_>, workdir: &std::path::Path) -> Vec<String> {
        let (command, _) = harness::native_client_command(spec, workdir, 1, 1);
        command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    let workdir = tempfile::tempdir().expect("create client workdir");
    let spec = |exchange, extra_args| ClientSpec {
        name: "client",
        server_url: "ws://127.0.0.1:1",
        game_name: "test",
        join_code: None,
        peers: 1,
        exchange,
        relay_payload: None,
        extra_args,
    };

    let godot = args(&spec(true, &["--channel-profile", "godot"]), workdir.path());
    assert!(godot.iter().any(|arg| arg == "--exchange"));
    assert!(
        godot
            .iter()
            .any(|arg| arg == "--interop-resend-expired-probe"),
        "a Godot exchange must pass the replacement flag: {godot:?}"
    );

    let reference = args(
        &spec(true, &["--channel-profile", "reference"]),
        workdir.path(),
    );
    assert!(reference.iter().any(|arg| arg == "--exchange"));
    assert!(
        !reference
            .iter()
            .any(|arg| arg == "--interop-resend-expired-probe"),
        "a reference exchange must not pass the Godot flag: {reference:?}"
    );

    let without_exchange = args(
        &spec(false, &["--channel-profile", "godot"]),
        workdir.path(),
    );
    assert!(!without_exchange.iter().any(|arg| arg == "--exchange"));
    assert!(!without_exchange
        .iter()
        .any(|arg| arg == "--interop-resend-expired-probe"));
}

/// Serializes the multi-process scenarios (see module docs).
static SCENARIO_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Fully degraded ceiling for a TWO-client-wave scenario (4 and 9): the
/// joiner wave spawns only after the pre-join gates, i.e. while the first
/// wave still lives.
///  - server spawn: up to 3 attempts x 15 s health deadline each (see
///    `spawn_server`) = 45 s;
///  - first wave: every process is hard-bounded by its own
///    `--max-runtime-secs 90` watchdog (see `spawn_client`) = 90 s;
///  - joiner wave: bounded by its own 90 s watchdog = 90 s.
const LATE_JOIN_SCENARIO_CEILING_SECS: u64 = 45 + 90 + 90;
/// Each ordinary one-wave scenario is bounded by server startup
/// plus one 90 s client watchdog; the departure regression uses 30 s clients.
const STANDARD_SCENARIO_CEILING_SECS: u64 = 45 + 90;
const DEPARTURE_SCENARIO_CEILING_SECS: u64 = 45 + 30;
// Connected cutoff cell: server startup plus its longer-lived incumbent.
const EXCHANGE_CUTOFF_SCENARIO_CEILING_SECS: u64 = 45 + 45;
// The opaque cell reuses its server for one additional bounded relay-only wave.
const UNSUPPORTED_FORMAT_WAVE_SECS: u64 = 30;
/// Restore cells: two 45 s client watchdogs and one 90 s WebRTC watchdog,
/// each with the harness's 45 s server-start ceiling.
const RESTORE_SCENARIO_CEILING_SECS: u64 = 2 * (45 + 45) + (45 + 90);
/// A test may queue behind every other test. Bounding that wait by the entire
/// suite's real composition remains conservative while keeping a degraded run
/// within the workflow's job policy (unlike multiplying the unique
/// two-wave ceiling by every scenario).
const SERIAL_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(
    2 * LATE_JOIN_SCENARIO_CEILING_SECS
        + 12 * STANDARD_SCENARIO_CEILING_SECS
        + DEPARTURE_SCENARIO_CEILING_SECS
        + EXCHANGE_CUTOFF_SCENARIO_CEILING_SECS
        + UNSUPPORTED_FORMAT_WAVE_SECS
        + RESTORE_SCENARIO_CEILING_SECS,
);

const RELIABLE: &str = "reliable";
const UNRELIABLE: &str = "unreliable";
const CLIENT_NAMES: [&str; 3] = ["c0", "c1", "c2"];
const TWO_CLIENT_NAMES: [&str; 2] = ["c0", "c1"];
/// Scenario 8 only: bind IPv6 exclusively, so an IPv6 host candidate is the
/// only thing this client can advertise. (No `--disable-mdns`: rtc 0.21's
/// default multicast-DNS mode is query-only, so native host candidates are
/// raw addresses either way.)
const IPV6_ARGS: [&str; 2] = ["--ip-family", "ipv6"];

async fn acquire_serial() -> tokio::sync::MutexGuard<'static, ()> {
    tokio::time::timeout(SERIAL_ACQUIRE_TIMEOUT, SCENARIO_SERIAL.lock())
        .await
        .expect("acquire the scenario serialization lock in time")
}

/// One fully drained multi-client scenario, indexed in spawn order.
struct ScenarioRun {
    /// Player id strings (creator first).
    ids: Vec<String>,
    /// Complete stdout event logs, same indexing.
    logs: Vec<Vec<Value>>,
    /// Recent stdout events plus captured stderr, same indexing.
    diagnostics: Vec<String>,
    /// Reaped process exit codes, same indexing.
    exit_codes: Vec<i32>,
}

impl ScenarioRun {
    fn other_ids(&self, index: usize) -> BTreeSet<&str> {
        self.ids
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .map(|(_, id)| id.as_str())
            .collect()
    }

    /// The client's pre-teardown event window (see [`scenario_window`]):
    /// scenario assertions exclude post-departure traffic such as the
    /// host-failover replans triggered by siblings exiting first.
    fn window(&self, index: usize) -> &[Value] {
        scenario_window(&self.logs[index])
    }

    fn diagnostics(&self, index: usize) -> &str {
        &self.diagnostics[index]
    }

    fn selected_pair_failure_context(&self, index: usize) -> String {
        let local = selected_pair_failure_context(
            TWO_CLIENT_NAMES[index],
            self.exit_codes[index],
            &self.logs[index],
            self.diagnostics(index),
        );
        if self.logs.len() != TWO_CLIENT_NAMES.len() {
            return local;
        }
        let peer_index = 1 - index;
        let peer = selected_pair_failure_context(
            TWO_CLIENT_NAMES[peer_index],
            self.exit_codes[peer_index],
            &self.logs[peer_index],
            self.diagnostics(peer_index),
        );
        format!("local evidence:\n{local}\npeer corroboration:\n{peer}")
    }
}

fn relay_payload_for(name: &str) -> String {
    format!("relay-from-{name}")
}

/// Per-client knobs for [`run_three_clients`]; everything else (names, the
/// creator/joiner split, run windows) follows the fixed 3-client pattern.
struct ClientConfig<'a> {
    exchange: bool,
    /// Send (and expect) the `relay-from-<name>` relay-floor payload.
    relay: bool,
    extra_args: &'a [&'a str],
    /// Connect to `/v2/ws` instead of `/v3/ws` (for pure-v2 members: a
    /// faithful v2 client would not know the v3 endpoint exists).
    v2_endpoint: bool,
}

impl ClientConfig<'_> {
    /// The scenario-1/2 default: full exchange + relay probe on `/v3/ws`.
    const fn full() -> Self {
        Self {
            exchange: true,
            relay: true,
            extra_args: &[],
            v2_endpoint: false,
        }
    }
}

/// Drain one client to EOF + reap it; it must exit 0 AND report that via its
/// final `exiting` event.
async fn drain_expect_success(client: &mut ClientProcess) -> i32 {
    let code = client.drain_to_exit(CLIENT_EXIT_TIMEOUT).await;
    assert_eq!(
        code,
        0,
        "client {} exited nonzero;\n{}",
        client.name,
        client.diagnostics()
    );
    let exiting = single_event(&client.events, "exiting", &client.name);
    assert_eq!(
        exiting.get("code").and_then(Value::as_i64),
        Some(0),
        "client {}: exiting event must report code 0",
        client.name
    );
    code
}

async fn await_event_count(
    client: &mut ClientProcess,
    event_name: &str,
    expected: usize,
    timeout: Duration,
) {
    while events_named(&client.events, event_name).len() < expected {
        client.await_event(event_name, timeout).await;
    }
}

/// Await a named event that satisfies `predicate`, including one already
/// recorded by an earlier await. Keeps multi-plan cells independent of the
/// order in which unrelated events were consumed.
async fn await_event_matching(
    client: &mut ClientProcess,
    event_name: &str,
    mut predicate: impl FnMut(&Value) -> bool,
    timeout: Duration,
) -> Value {
    if let Some(event) = client
        .events
        .iter()
        .find(|event| {
            event.get("event").and_then(Value::as_str) == Some(event_name) && predicate(event)
        })
        .cloned()
    {
        return event;
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "{event_name}: predicate wait timed out"
        );
        let event = client.await_event(event_name, remaining).await;
        if predicate(&event) {
            return event;
        }
    }
}

/// Wait until `client` recorded one relay payload from every expected sender.
async fn await_relay_receipts(client: &mut ClientProcess, expected: &BTreeSet<String>, who: &str) {
    let mut seen: BTreeSet<String> = client
        .events
        .iter()
        .filter(|event| event["event"] == "game_data_received")
        .filter_map(|event| event["from"].as_str().map(str::to_string))
        .filter(|from| expected.contains(from))
        .collect();
    while seen.len() < expected.len() {
        let event = client
            .await_event("game_data_received", EVENT_TIMEOUT)
            .await;
        if let Some(from) = event["from"].as_str() {
            if expected.contains(from) {
                seen.insert(from.to_string());
            }
        }
    }
    assert_eq!(&seen, expected, "{who}: relay receipt set");
}

/// Spawn the server with the given default topology, run the 3-client flow
/// (creator + 2 joiners by room code, per-client [`ClientConfig`]) to
/// completion, assert every process exits 0, and return the event logs.
async fn run_three_clients(
    default_topology: &str,
    game_name: &str,
    configs: &[ClientConfig<'_>; 3],
) -> ScenarioRun {
    let server = spawn_server(default_topology).await;
    // Holds the clients' captured stderr logs for failure diagnostics.
    let workdir = tempfile::tempdir().expect("create client workdir");
    let success_release_file = workdir.path().join("release-successful-clients");
    let success_release_path = success_release_file
        .to_str()
        .expect("temporary success-release path is UTF-8");

    let urls: Vec<String> = configs
        .iter()
        .map(|config| {
            if config.v2_endpoint {
                server.v2_ws_url()
            } else {
                server.v3_ws_url()
            }
        })
        .collect();
    let payloads: Vec<Option<String>> = CLIENT_NAMES
        .iter()
        .zip(configs)
        .map(|(name, config)| config.relay.then(|| relay_payload_for(name)))
        .collect();

    let creator_args: Vec<&str> = configs[0]
        .extra_args
        .iter()
        .copied()
        .chain(["--success-release-file", success_release_path])
        .collect();
    let mut creator = spawn_client(
        &ClientSpec {
            name: CLIENT_NAMES[0],
            server_url: &urls[0],
            game_name,
            join_code: None,
            peers: 3,
            exchange: configs[0].exchange,
            relay_payload: payloads[0].as_deref(),
            extra_args: &creator_args,
        },
        workdir.path(),
    );
    // The creator's stdout supplies the room code for the joiners.
    let created = creator.await_event("room_created", EVENT_TIMEOUT).await;
    let room_code = str_field(&created, "room_code").to_string();

    let spawn_joiner = |index: usize| {
        let client_args: Vec<&str> = configs[index]
            .extra_args
            .iter()
            .copied()
            .chain(["--success-release-file", success_release_path])
            .collect();
        spawn_client(
            &ClientSpec {
                name: CLIENT_NAMES[index],
                server_url: &urls[index],
                game_name,
                join_code: Some(&room_code),
                peers: 3,
                exchange: configs[index].exchange,
                relay_payload: payloads[index].as_deref(),
                extra_args: &client_args,
            },
            workdir.path(),
        )
    };
    let mut clients = [creator, spawn_joiner(1), spawn_joiner(2)];

    // A local SCTP send completion is not remote delivery. Hold all clients
    // until every process independently reports complete success criteria, so
    // sibling teardown cannot erase an outstanding exchange obligation.
    let completion = await_client_observations(clients.each_mut().map(await_client_success)).await;
    if completion != [true; 3] {
        let reports = clients.each_ref().map(|client| {
            let player_id = client
                .events
                .iter()
                .find(|event| event["event"] == "room_joined")
                .and_then(|event| event["player_id"].as_str())
                .unwrap_or("<unassigned>");
            format!(
                "{} player_id={player_id}\n{}",
                client.name,
                client.diagnostics()
            )
        });
        panic!(
            "three-client {default_topology} success gates failed ({completion:?});\n{}",
            reports.join("\n")
        );
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    for client in &mut clients {
        client.assert_running("while held at the shared success barrier");
    }
    for client in &clients {
        assert!(
            events_named(&client.events, "player_left").is_empty(),
            "{} observed a departure before the success barrier;\n{}",
            client.name,
            client.diagnostics()
        );
    }
    std::fs::write(&success_release_file, b"release").expect("release successful clients together");

    // Drain everyone to EOF + reap; every client must succeed on its own and
    // report that through the exiting event.
    let mut exit_codes = Vec::with_capacity(clients.len());
    for client in &mut clients {
        exit_codes.push(drain_expect_success(client).await);
    }

    let ids: Vec<String> = clients
        .iter()
        .map(|client| player_id_of(&client.events, &client.name))
        .collect();
    let distinct: BTreeSet<&String> = ids.iter().collect();
    assert_eq!(distinct.len(), 3, "player ids must be distinct: {ids:?}");
    let diagnostics = clients.iter().map(ClientProcess::diagnostics).collect();

    ScenarioRun {
        ids,
        // `ClientProcess` implements `Drop`, so take the log instead of
        // moving the field out (the drained child is already reaped).
        logs: clients
            .into_iter()
            .map(|mut client| std::mem::take(&mut client.events))
            .collect(),
        diagnostics,
        exit_codes,
    }
}

/// The scenario-1/2 shape: all three clients with exchange + relay probes.
async fn run_three_client_scenario(default_topology: &str, game_name: &str) -> ScenarioRun {
    run_three_clients(
        default_topology,
        game_name,
        &[
            ClientConfig::full(),
            ClientConfig::full(),
            ClientConfig::full(),
        ],
    )
    .await
}

/// Run the smallest complete WebRTC mesh: two real client processes establish
/// one pair and exchange on both data channels. Keeping this independent of the
/// three-client matrix gives non-Linux CI a fast live-transport proof without
/// weakening the full Linux suite.
async fn run_two_peer_mesh(game_name: &str, extra_args: &[&str]) -> ScenarioRun {
    let mut server = spawn_server("mesh").await;
    let workdir = tempfile::tempdir().expect("create client workdir");
    let url = server.v3_ws_url();
    let success_release_file = workdir.path().join("release-successful-clients");
    let success_release_path = success_release_file
        .to_str()
        .expect("temporary success-release path is UTF-8");
    let client_args: Vec<&str> = extra_args
        .iter()
        .copied()
        .chain(["--success-release-file", success_release_path])
        .collect();

    let mut creator = spawn_client(
        &ClientSpec {
            name: TWO_CLIENT_NAMES[0],
            server_url: &url,
            game_name,
            join_code: None,
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &client_args,
        },
        workdir.path(),
    );
    let created = creator.await_event("room_created", EVENT_TIMEOUT).await;
    let room_code = str_field(&created, "room_code").to_string();
    let joiner = spawn_client(
        &ClientSpec {
            name: TWO_CLIENT_NAMES[1],
            server_url: &url,
            game_name,
            join_code: Some(&room_code),
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &client_args,
        },
        workdir.path(),
    );

    let mut clients = vec![creator, joiner];
    for client in &mut clients {
        client
            .await_event("success_criteria_met", CLIENT_EXIT_TIMEOUT)
            .await;
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    for client in &mut clients {
        client.assert_running("while held at the shared success barrier");
    }
    for client in &clients {
        assert!(
            events_named(&client.events, "player_left").is_empty(),
            "{} observed a departure before the success barrier;\n{}",
            client.name,
            client.diagnostics()
        );
    }
    std::fs::write(&success_release_file, b"release").expect("release successful clients together");
    let mut exit_codes = Vec::with_capacity(clients.len());
    for client in &mut clients {
        exit_codes.push(drain_expect_success(client).await);
    }
    server.shutdown().await;

    let ids: Vec<String> = clients
        .iter()
        .map(|client| player_id_of(&client.events, &client.name))
        .collect();
    assert_ne!(ids[0], ids[1], "the two clients need distinct identities");
    let diagnostics = clients.iter().map(ClientProcess::diagnostics).collect();

    ScenarioRun {
        ids,
        logs: clients
            .into_iter()
            .map(|mut client| std::mem::take(&mut client.events))
            .collect(),
        diagnostics,
        exit_codes,
    }
}

/// Assert the client's single `session_plan` event and return it.
fn session_plan<'a>(
    events: &'a [Value],
    who: &str,
    topology: &str,
    expected_peer_count: usize,
) -> &'a Value {
    let plan = single_event(events, "session_plan", who);
    assert_eq!(str_field(plan, "topology"), topology, "{who} plan topology");
    assert_eq!(
        str_field(plan, "transport"),
        "webrtc",
        "{who} plan transport"
    );
    assert_eq!(str_field(plan, "fallback"), "relay", "{who} plan fallback");
    assert_eq!(
        plan.get("ice_servers_count").and_then(Value::as_u64),
        Some(0),
        "{who}: the no-external-network server config must yield zero ICE servers"
    );
    let peers = plan_peers(plan, who);
    assert_eq!(
        peers.len(),
        expected_peer_count,
        "{who} plan must list exactly {expected_peer_count} peers: {plan}"
    );
    plan
}

/// Assert the universal v3 relay-floor plan: explicit and pairing-free.
fn relay_session_plan<'a>(events: &'a [Value], who: &str) -> &'a Value {
    let plan = single_event(events, "session_plan", who);
    assert_eq!(str_field(plan, "topology"), "relay", "{who} plan topology");
    assert_eq!(
        str_field(plan, "transport"),
        "relay",
        "{who} plan transport"
    );
    assert_eq!(str_field(plan, "fallback"), "relay", "{who} plan fallback");
    assert!(
        plan.get("host").is_some_and(Value::is_null),
        "{who}: relay plan must not name a host: {plan}"
    );
    assert!(
        plan_peers(plan, who).is_empty(),
        "{who}: relay plan must have no peers"
    );
    assert_eq!(
        plan.get("ice_servers_count").and_then(Value::as_u64),
        Some(0),
        "{who}: relay plan must not carry ICE servers"
    );
    plan
}

/// The `(player_id, initiate)` peer entries of a `session_plan` event.
fn plan_peers(plan: &Value, who: &str) -> Vec<(String, bool)> {
    plan.get("peers")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{who}: session_plan has no peers array: {plan}"))
        .iter()
        .map(|peer| {
            (
                str_field(peer, "player_id").to_string(),
                peer.get("initiate")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| panic!("{who}: plan peer missing initiate: {peer}")),
            )
        })
        .collect()
}

/// Assert exactly one `p2p_pair_connected` per expected peer (and none else).
fn assert_pair_connected_exactly(events: &[Value], who: &str, expected_peers: &BTreeSet<&str>) {
    let events = events_named(events, "p2p_pair_connected");
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for event in &events {
        *seen.entry(str_field(event, "peer")).or_default() += 1;
    }
    let seen_peers: BTreeSet<&str> = seen.keys().copied().collect();
    assert_eq!(
        seen_peers, *expected_peers,
        "{who}: p2p_pair_connected peers mismatch"
    );
    for (peer, count) in seen {
        assert_eq!(count, 1, "{who}: duplicate p2p_pair_connected for {peer}");
    }
}

/// Assert the exchange receive matrix: exactly one `channel_message` per
/// (sender, label), with the documented `{"from","channel","seq"}` payload —
/// and no messages from anyone outside `senders`.
fn assert_exchange_received_from(events: &[Value], who: &str, senders: &BTreeSet<&str>) {
    for receipt in events_named(events, "channel_message") {
        let generation = receipt["generation"]
            .as_u64()
            .filter(|generation| *generation > 0)
            .expect("every received packet retains its physical generation");
        assert!(
            events.iter().any(|event| event["event"] == "channel_open"
                && event["peer"] == receipt["peer"]
                && event["label"] == receipt["label"]
                && event["generation"] == generation),
            "{who}: receipt must identify its own open channel: {receipt}"
        );
        assert!(
            events.iter().any(|event| event["event"] == "pc_state"
                && event["peer"] == receipt["peer"]
                && event["generation"] == generation),
            "{who}: receipt must identify its own connection: {receipt}"
        );
    }
    let events = events_named(events, "channel_message");
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for event in &events {
        let peer = str_field(event, "peer").to_string();
        let label = str_field(event, "label").to_string();
        assert!(
            senders.contains(peer.as_str()),
            "{who}: unexpected channel_message from non-pair peer {peer}: {event}"
        );
        let text: Value = serde_json::from_str(str_field(event, "text")).unwrap_or_else(|error| {
            panic!("{who}: channel_message text is not JSON ({error}): {event}")
        });
        assert_eq!(
            str_field(&text, "from"),
            peer,
            "{who}: exchange payload `from` must name the sending peer"
        );
        assert_eq!(
            str_field(&text, "channel"),
            label,
            "{who}: exchange payload `channel` must name its channel"
        );
        assert_eq!(
            text.get("seq").and_then(Value::as_u64),
            Some(0),
            "{who}: exchange payload seq must be 0"
        );
        *counts.entry((peer, label)).or_default() += 1;
    }
    for sender in senders {
        for label in [RELIABLE, UNRELIABLE] {
            assert_eq!(
                counts.get(&((*sender).to_string(), label.to_string())),
                Some(&1),
                "{who}: expected exactly one `{label}` message from {sender}; got {counts:?}"
            );
        }
    }
    assert_eq!(
        counts.len(),
        senders.len() * 2,
        "{who}: stray (peer,label) channel_message entries: {counts:?}"
    );
}

/// Assert exactly one `channel_message_sent` per (recipient, label).
fn assert_exchange_sent_to(events: &[Value], who: &str, recipients: &BTreeSet<&str>) {
    let events = events_named(events, "channel_message_sent");
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for event in &events {
        let peer = str_field(event, "peer").to_string();
        assert!(
            recipients.contains(peer.as_str()),
            "{who}: unexpected channel_message_sent to non-pair peer {peer}: {event}"
        );
        *counts
            .entry((peer, str_field(event, "label").to_string()))
            .or_default() += 1;
    }
    for recipient in recipients {
        for label in [RELIABLE, UNRELIABLE] {
            assert_eq!(
                counts.get(&((*recipient).to_string(), label.to_string())),
                Some(&1),
                "{who}: expected exactly one `{label}` send to {recipient}; got {counts:?}"
            );
        }
    }
}

/// Assert that the overall WebRTC status initially resolves `true` and every
/// later report is a real state transition. A sibling may exit after the
/// exchange criteria are met, producing a legitimate `true -> false` report
/// before this process drains; teardown ordering is not part of the session
/// success contract.
fn assert_transport_status_true(full_log: &[Value], who: &str) {
    let connected = transport_status_sequence(full_log, who);
    assert_eq!(
        connected.first(),
        Some(&true),
        "{who}: overall webrtc status must initially resolve connected: {connected:?}"
    );
    assert!(
        connected.windows(2).all(|states| states[0] != states[1]),
        "{who}: transport reports must be deduplicated state transitions: {connected:?}"
    );
    assert_eq!(
        events_named(full_log, "fallback_engaged").len(),
        connected.iter().filter(|&&state| !state).count(),
        "{who}: every disconnected transition must engage the relay fallback"
    );
}

fn transport_status_sequence(full_log: &[Value], who: &str) -> Vec<bool> {
    let statuses = events_named(full_log, "transport_status_sent");
    assert!(!statuses.is_empty(), "{who}: no transport status was sent");
    statuses
        .iter()
        .map(|status| {
            assert_eq!(str_field(status, "transport"), "webrtc", "{who} transport");
            status
                .get("connected")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| panic!("{who}: status lacks connected flag: {status}"))
        })
        .collect()
}

fn before_nth_event<'a>(events: &'a [Value], event_name: &str, occurrence: usize) -> &'a [Value] {
    assert!(occurrence > 0, "event occurrence is one-indexed");
    let mut seen = 0;
    let end = events
        .iter()
        .position(|event| {
            if event.get("event").and_then(Value::as_str) == Some(event_name) {
                seen += 1;
            }
            seen == occurrence
        })
        .unwrap_or(events.len());
    &events[..end]
}

/// Assert exactly one `peer_transport_status{webrtc, <flag>}` per expected
/// reporter (and none from anyone else).
fn assert_peer_status_fan_out(events: &[Value], who: &str, expected: &BTreeMap<&str, bool>) {
    let events = events_named(events, "peer_transport_status");
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for event in &events {
        assert_eq!(
            str_field(event, "transport"),
            "webrtc",
            "{who}: fan-out transport"
        );
        let peer = str_field(event, "peer");
        let Some(&connected) = expected.get(peer) else {
            panic!("{who}: unexpected status reporter {peer}: {event}");
        };
        assert_eq!(
            event.get("connected").and_then(Value::as_bool),
            Some(connected),
            "{who}: fan-out connected flag from {peer}"
        );
        *counts.entry(peer).or_default() += 1;
    }
    let seen: BTreeSet<&str> = counts.keys().copied().collect();
    let reporters: BTreeSet<&str> = expected.keys().copied().collect();
    assert_eq!(
        seen, reporters,
        "{who}: must hear exactly the expected members' status reports"
    );
    for (peer, count) in counts {
        assert_eq!(
            count, 1,
            "{who}: server dedup must fan out exactly one report from {peer}"
        );
    }
}

/// Assert the exact ordered connected-state sequence received from each peer.
fn assert_peer_status_sequences(events: &[Value], who: &str, expected: &BTreeMap<&str, Vec<bool>>) {
    let events = events_named(events, "peer_transport_status");
    let mut actual: BTreeMap<&str, Vec<bool>> = BTreeMap::new();
    for event in &events {
        assert_eq!(
            str_field(event, "transport"),
            "webrtc",
            "{who}: fan-out transport"
        );
        let peer = str_field(event, "peer");
        assert!(
            expected.contains_key(peer),
            "{who}: unexpected status reporter {peer}: {event}"
        );
        let connected = event
            .get("connected")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| panic!("{who}: status lacks connected flag: {event}"));
        actual.entry(peer).or_default().push(connected);
    }
    assert_eq!(actual, *expected, "{who}: unexpected peer status sequences");
}

/// Assert this client's relay-floor traffic: exactly one `game_data_sent`,
/// plus exactly one received `relay_msg` payload per expected sender id (and
/// none from anyone else).
fn assert_relay_floor_traffic(events: &[Value], who: &str, expected: &BTreeMap<&str, &str>) {
    single_event(events, "game_data_sent", who);
    let received = events_named(events, "game_data_received");
    let mut by_sender: BTreeMap<&str, &str> = BTreeMap::new();
    for event in &received {
        let from = str_field(event, "from");
        let payload = event
            .get("payload")
            .and_then(|payload| payload.get("relay_msg"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{who}: game_data_received without relay_msg: {event}"));
        let previous = by_sender.insert(from, payload);
        assert!(
            previous.is_none(),
            "{who}: duplicate relay payload from {from}"
        );
    }
    assert_eq!(
        by_sender, *expected,
        "{who}: relay payloads by sender must match the expectation exactly"
    );
}

/// Assert the relay floor stayed live: this client sent its payload and
/// received exactly the other members' distinct payloads over the WebSocket.
fn assert_live_relay_floor(run: &ScenarioRun, index: usize) {
    let who = CLIENT_NAMES[index];
    let expected_owned: Vec<(&str, String)> = run
        .ids
        .iter()
        .enumerate()
        .filter(|(other_index, _)| *other_index != index)
        .map(|(other_index, other_id)| {
            (
                other_id.as_str(),
                relay_payload_for(CLIENT_NAMES[other_index]),
            )
        })
        .collect();
    let expected: BTreeMap<&str, &str> = expected_owned
        .iter()
        .map(|(other_id, payload)| (*other_id, payload.as_str()))
        .collect();
    assert_relay_floor_traffic(run.window(index), who, &expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn mesh_n3_full_webrtc_session_with_live_relay_floor() {
    let _serial = acquire_serial().await;
    let run = run_three_client_scenario("mesh", "interop-mesh3").await;

    // Per-recipient plans + the GLOBAL glare matrix: union of
    // (recipient, peer, initiate) must be total and antisymmetric, with the
    // lexicographically smaller UUID initiating (the deterministic offerer rule).
    let mut matrix: BTreeMap<(String, String), bool> = BTreeMap::new();
    for (index, who) in CLIENT_NAMES.iter().enumerate() {
        let plan = session_plan(run.window(index), who, "mesh", 2);
        assert!(
            plan.get("host").is_some_and(Value::is_null),
            "mesh plans elect no host: {plan}"
        );
        let peers = plan_peers(plan, who);
        let peer_ids: BTreeSet<&str> = peers.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            peer_ids,
            run.other_ids(index),
            "{who}: plan must list exactly the other members"
        );
        for (peer_id, initiate) in peers {
            matrix.insert((run.ids[index].clone(), peer_id), initiate);
        }
    }
    let uuids: Vec<Uuid> = run
        .ids
        .iter()
        .map(|id| Uuid::parse_str(id).expect("player ids are UUIDs"))
        .collect();
    for a in 0..3 {
        for b in 0..3 {
            if uuids[a] >= uuids[b] {
                continue;
            }
            let smaller = &run.ids[a];
            let larger = &run.ids[b];
            assert_eq!(
                matrix.get(&(smaller.clone(), larger.clone())),
                Some(&true),
                "{smaller} (smaller UUID) must offer to {larger}"
            );
            assert_eq!(
                matrix.get(&(larger.clone(), smaller.clone())),
                Some(&false),
                "{larger} (larger UUID) must answer {smaller}, not offer"
            );
        }
    }
    assert_eq!(matrix.len(), 6, "glare matrix must cover all ordered pairs");

    for (index, who) in CLIENT_NAMES.iter().enumerate() {
        let others = run.other_ids(index);
        let others_true: BTreeMap<&str, bool> = others.iter().map(|peer| (*peer, true)).collect();
        // 2 connected-pair events per client = 6 directed endpoints total.
        assert_pair_connected_exactly(run.window(index), who, &others);
        // Channel matrix: both labels from both peers = 12 receive events total.
        assert_exchange_received_from(&run.logs[index], who, &others);
        assert_exchange_sent_to(&run.logs[index], who, &others);
        // Transport-fallback status + session-008 fan-out.
        assert_transport_status_true(&run.logs[index], who);
        assert_peer_status_fan_out(run.window(index), who, &others_true);
        // The relay floor carried GameData in the same session window as the
        // live pairs (no relay/pair ordering is asserted — empirically the
        // relay matrix usually completes BEFORE pairs connect; post-pair
        // WebSocket liveness is what the status fan-outs above prove).
        assert_live_relay_floor(&run, index);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn host_star_n3_webrtc() {
    let _serial = acquire_serial().await;
    let run = run_three_client_scenario("host", "interop-host3").await;

    // All plans agree on the same non-null host; with no designated authority
    // the server elects the earliest joiner — the creator.
    let host_id = run.ids[0].clone();
    let client_ids: BTreeSet<&str> = run.other_ids(0);

    // Host plan: exactly the two clients, none of which the host offers to
    // (clients offer to the host; the host answers all — the host offerer rule).
    let host_plan = session_plan(run.window(0), CLIENT_NAMES[0], "host", 2);
    assert_eq!(
        str_field(host_plan, "host"),
        host_id,
        "the host's own plan must name it as the elected host"
    );
    let host_peers = plan_peers(host_plan, CLIENT_NAMES[0]);
    let host_peer_ids: BTreeSet<&str> = host_peers.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        host_peer_ids, client_ids,
        "the host's plan must list exactly the clients"
    );
    for (peer_id, initiate) in &host_peers {
        assert!(
            !initiate,
            "host must not initiate toward {peer_id} (clients offer to the host)"
        );
    }

    // Client plans: exactly the host, with initiate=true.
    for (index, who) in CLIENT_NAMES.iter().enumerate().skip(1) {
        let plan = session_plan(run.window(index), who, "host", 1);
        assert_eq!(
            str_field(plan, "host"),
            host_id,
            "{who}: plan must name the elected host"
        );
        let peers = plan_peers(plan, who);
        assert_eq!(peers[0].0, host_id, "client peer must be the host");
        assert!(
            peers[0].1,
            "{who}: client offers to the host (fixed star direction)"
        );
    }

    // Pairs exist ONLY along star edges: host<->each client (4 directed
    // endpoints), never client<->client.
    assert_pair_connected_exactly(run.window(0), CLIENT_NAMES[0], &client_ids);
    for (index, who) in CLIENT_NAMES.iter().enumerate().skip(1) {
        let host_only: BTreeSet<&str> = BTreeSet::from([host_id.as_str()]);
        assert_pair_connected_exactly(run.window(index), who, &host_only);
        // Exchange completes host<->client in both directions on both
        // channels; the receive/send assertions also reject any
        // client<->client channel traffic.
        assert_exchange_received_from(&run.logs[index], who, &host_only);
        assert_exchange_sent_to(&run.logs[index], who, &host_only);
        assert_transport_status_true(&run.logs[index], who);
    }
    assert_exchange_received_from(&run.logs[0], CLIENT_NAMES[0], &client_ids);
    assert_exchange_sent_to(&run.logs[0], CLIENT_NAMES[0], &client_ids);
    assert_transport_status_true(&run.logs[0], CLIENT_NAMES[0]);

    // The relay floor stays live in a star too.
    for index in 0..3 {
        assert_live_relay_floor(&run, index);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mesh_n3_partial_ice_cripple_relay_fallback() {
    let _serial = acquire_serial().await;
    qualify_partial_ice_fallback("reference").await;
}

/// #1240: negotiated channels keep the healthy mesh edge live during ICE failure.
#[tokio::test(flavor = "multi_thread")]
async fn godot_profile_partial_ice_failure_preserves_gameplay_and_relay() {
    let _serial = acquire_serial().await;
    for profile in ["godot", "godot-stable"] {
        qualify_partial_ice_fallback(profile).await;
    }
}

async fn qualify_partial_ice_fallback(profile: &str) {
    // All members run a SHORT P2P window: the crippled pairs can never
    // connect (the crippled endpoint registers no local candidate and applies
    // no remote candidate), so every member
    // resolves its overall status at this deadline — the healthy pair with
    // one connected pair (>= 1 rule => true), the crippled member with zero
    // (=> false + fallback). 6 s comfortably covers the healthy pair's
    // loopback establishment.
    let healthy_args = [
        "--p2p-timeout-secs",
        "6",
        "--p2p-retry-count",
        "0",
        "--channel-profile",
        profile,
    ];
    let crippled_args = [
        "--p2p-timeout-secs",
        "6",
        "--p2p-retry-count",
        "0",
        "--cripple-ice",
        "--channel-profile",
        profile,
    ];
    let run = run_three_clients(
        "mesh",
        "interop-fallback3",
        &[
            ClientConfig {
                exchange: true,
                relay: true,
                extra_args: &healthy_args,
                v2_endpoint: false,
            },
            ClientConfig {
                exchange: true,
                relay: true,
                extra_args: &healthy_args,
                v2_endpoint: false,
            },
            // The crippled member registers no usable local candidates and
            // drops candidate signals both ways; no --exchange (its pairs
            // never open).
            ClientConfig {
                exchange: false,
                relay: true,
                extra_args: &crippled_args,
                v2_endpoint: false,
            },
        ],
    )
    .await;
    const CRIPPLED: usize = 2;

    // Finalization is unaffected by runtime ICE health: every member
    // advertises mesh+webrtc, so all three plans are normal mesh plans
    // listing the other two members.
    let mut generation = None;
    for (index, who) in CLIENT_NAMES.iter().enumerate() {
        let plan = session_plan(run.window(index), who, "mesh", 2);
        if let Some(expected) = generation {
            assert_eq!(plan["generation"], expected);
        }
        generation = Some(plan["generation"].clone());
        assert!(plan["host"].is_null());
        let expected_pairs: BTreeSet<_> = run
            .other_ids(index)
            .iter()
            .map(|peer| ((*peer).to_string(), run.ids[index].as_str() < *peer))
            .collect();
        assert_eq!(
            plan_peers(plan, who).into_iter().collect::<BTreeSet<_>>(),
            expected_pairs
        );
        let peer_ids: BTreeSet<String> = plan_peers(plan, who)
            .into_iter()
            .map(|(id, _initiate)| id)
            .collect();
        let peer_ids: BTreeSet<&str> = peer_ids.iter().map(String::as_str).collect();
        assert_eq!(
            peer_ids,
            run.other_ids(index),
            "{who}: plan must list exactly the other members"
        );
    }

    // The healthy pair: exactly one connected pair each (the OTHER healthy
    // member, never the crippled one) and the full channel matrix between
    // them — 2 receive events per member, 4 across the pair.
    for (index, other) in [(0_usize, 1_usize), (1, 0)] {
        let who = CLIENT_NAMES[index];
        let other_only: BTreeSet<&str> = BTreeSet::from([run.ids[other].as_str()]);
        assert_pair_connected_exactly(run.window(index), who, &other_only);
        let labels: &[&str] = if profile.starts_with("godot") {
            &["reliable", "ordered", "unreliable"]
        } else {
            &["reliable", "unreliable"]
        };
        let opened = events_named(run.window(index), "channel_open");
        let expected_opened: BTreeSet<_> = labels
            .iter()
            .map(|label| (run.ids[other].as_str(), *label))
            .collect();
        assert_eq!(opened.len(), labels.len());
        assert_eq!(
            opened
                .iter()
                .map(|event| (str_field(event, "peer"), str_field(event, "label")))
                .collect::<BTreeSet<_>>(),
            expected_opened
        );
        assert_exchange_received_from(&run.logs[index], who, &other_only);
        assert_exchange_sent_to(&run.logs[index], who, &other_only);
        // >= 1 pair connected at the deadline => overall webrtc status true.
        assert_transport_status_true(&run.logs[index], who);
    }

    // The crippled member: ZERO pairs and zero channel traffic, exactly one
    // overall {webrtc, false} report, and the explicit fallback marker.
    let crippled_log = &run.logs[CRIPPLED];
    let crippled_name = CLIENT_NAMES[CRIPPLED];
    for name in [
        "p2p_pair_connected",
        "channel_open",
        "channel_message",
        "channel_message_sent",
        "ice_candidate_dropped",
    ] {
        assert!(
            events_named(crippled_log, name).is_empty(),
            "{crippled_name}: crippled ICE must produce no `{name}` events"
        );
    }
    let status = single_event(crippled_log, "transport_status_sent", crippled_name);
    assert_eq!(
        str_field(status, "transport"),
        "webrtc",
        "{crippled_name}: status transport"
    );
    assert_eq!(
        status.get("connected").and_then(Value::as_bool),
        Some(false),
        "{crippled_name}: zero connected pairs must resolve connected=false"
    );
    assert_eq!(
        events_named(crippled_log, "fallback_engaged").len(),
        1,
        "{crippled_name}: a zero-pair resolution must engage the relay fallback exactly once"
    );

    for (index, who) in CLIENT_NAMES.iter().enumerate() {
        let timeout_lines: Vec<_> = run
            .diagnostics(index)
            .lines()
            .filter(|line| line.contains("P2P connection timed out"))
            .collect();
        assert_eq!(
            timeout_lines.len(),
            if index == CRIPPLED { 2 } else { 1 },
            "{}: report each incomplete peer once; {}",
            who,
            run.diagnostics(index)
        );
        for peer in run.other_ids(index) {
            assert_eq!(
                timeout_lines.iter().any(|line| line.contains(peer)),
                index == CRIPPLED || peer == run.ids[CRIPPLED],
                "{}: timeout diagnostics must identify only incomplete peers",
                who
            );
        }
        for line in timeout_lines {
            for field in [
                "generation",
                "remote_description_set",
                "pending_remote_candidates",
                "registered",
                "open_observed",
            ] {
                assert!(line.contains(field), "missing {field}: {line}");
            }
        }
    }

    // Asymmetric fan-out matrix: the healthy members observe the OTHER
    // healthy member's `true` AND the crippled member's `false`; the crippled
    // member observes two `true`s. Exactly one report per reporter (dedup).
    let crippled_id = run.ids[CRIPPLED].as_str();
    for (index, healthy_other) in [(0_usize, 1_usize), (1, 0)] {
        let expected: BTreeMap<&str, bool> = BTreeMap::from([
            (run.ids[healthy_other].as_str(), true),
            (crippled_id, false),
        ]);
        assert_peer_status_fan_out(run.window(index), CLIENT_NAMES[index], &expected);
    }
    let expected_for_crippled: BTreeMap<&str, bool> =
        BTreeMap::from([(run.ids[0].as_str(), true), (run.ids[1].as_str(), true)]);
    assert_peer_status_fan_out(run.window(CRIPPLED), crippled_name, &expected_for_crippled);

    // The relay floor serves EVERY member — the crippled one entirely: its
    // payload reached both healthy members and it received both of theirs.
    for index in 0..3 {
        assert_live_relay_floor(&run, index);
    }
}

/// Parse a player-id string as a UUID (for deterministic-offerer assertions).
fn uuid_of(id: &str) -> Uuid {
    Uuid::parse_str(id).unwrap_or_else(|error| panic!("player id {id} is not a UUID: {error}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn late_join_authoritative_replan_real_webrtc_n3() {
    let _serial = acquire_serial().await;
    qualify_late_join_authoritative_replan("reference", &["reliable", "unreliable"]).await;
}

/// #1240: retain all negotiated channels across a live three-player seat replacement.
#[tokio::test(flavor = "multi_thread")]
async fn godot_profile_late_join_rebuilds_live_three_player_mesh() {
    let _serial = acquire_serial().await;
    for profile in ["godot", "godot-stable"] {
        qualify_late_join_authoritative_replan(profile, &["reliable", "ordered", "unreliable"])
            .await;
    }
}

async fn await_incumbent_pre_join(incumbent: &mut ClientProcess) {
    for event_name in [
        "p2p_pair_connected",
        "player_left",
        "transport_status_sent",
        "peer_transport_status",
        "game_data_received",
    ] {
        incumbent
            .await_event_or_recorded(event_name, EVENT_TIMEOUT)
            .await;
    }
    for name in ["channel_message", "channel_message_sent"] {
        await_event_count(incumbent, name, 2, EVENT_TIMEOUT).await;
    }
}

async fn await_client_observations<const N: usize>(
    observations: [impl std::future::Future<Output = ()>; N],
) -> [bool; N] {
    use futures_util::FutureExt;
    let results = futures_util::future::join_all(
        observations
            .into_iter()
            .map(|observation| std::panic::AssertUnwindSafe(observation).catch_unwind()),
    )
    .await;
    std::array::from_fn(|index| results[index].is_ok())
}

async fn await_client_success(client: &mut ClientProcess) {
    client
        .await_event("success_criteria_met", CLIENT_EXIT_TIMEOUT)
        .await;
}

/// #1639: retain every endpoint when either the pre-join or success gate fails.
#[tokio::test]
async fn client_observation_failure_retains_all_endpoint_results() {
    for failed in 0..3 {
        let completed: [std::cell::Cell<bool>; 3] =
            std::array::from_fn(|_| std::cell::Cell::new(false));
        let completed = &completed;
        let result = await_client_observations([0, 1, 2].map(|index| async move {
            if index == failed {
                panic!("endpoint has a missing unreliable receipt");
            }
            tokio::task::yield_now().await;
            completed[index].set(true);
        }))
        .await;
        for index in 0..3 {
            assert_eq!(result[index], index != failed);
            assert_eq!(completed[index].get(), index != failed);
        }
    }
    assert_eq!(
        await_client_observations([0, 1, 2].map(|_| async {})).await,
        [true; 3]
    );
}

#[tokio::test]
async fn held_client_observation_keeps_all_endpoint_readers_active() {
    let readers = tokio::sync::Barrier::new(3);
    let readers = &readers;
    let results = tokio::time::timeout(
        Duration::from_secs(1),
        await_client_observations([0, 1, 2].map(|_| async move {
            readers.wait().await;
        })),
    )
    .await
    .expect("all endpoint readers must progress while another reader waits");
    assert_eq!(results, [true; 3]);
}

async fn qualify_late_join_authoritative_replan(profile: &str, labels: &[&str]) {
    let server = spawn_server("mesh").await;
    let server_url = server.v3_ws_url();
    let workdir = tempfile::tempdir().expect("create client workdir");
    let game_name = "interop-latejoin3";
    let success_release_file = workdir.path().join("release-late-join-clients");
    let success_release_path = success_release_file
        .to_str()
        .expect("temporary success-release path is UTF-8");
    assert!(
        !success_release_file.exists(),
        "success release path must start absent"
    );

    // A late join into a finalized room with a free seat is a seat fill: a
    // 3-seat room finalizes with the two incumbents plus a
    // seat-holder that departs right after GameStarting (without ever
    // pairing), and the late joiner then fills the freed seat. The incumbents
    // gate their exit on having seen 4 distinct members (themselves, each
    // other, the seat-holder, and the joiner), so they cannot finish the
    // session before the joiner arrives.
    //
    // Everyone except the seat-holder runs a `--relay-payload` probe: the
    // incumbents send theirs at GameStarting (pre-join), the late joiner
    // sends on ENTRY into the finalized room (GameStarting pre-dates its join
    // and never re-fires — the late-join arming path under test). Receiving
    // the joiner's payload is part of the incumbents' exit criteria
    // (`--peers 3` => two distinct senders: the other incumbent + the
    // joiner), which makes its receipt deterministic, not merely likely.
    let incumbent_args = [
        "--channel-profile",
        profile,
        "--expect-total-peers",
        "4",
        "--success-release-file",
        success_release_path,
    ];
    let joiner_args = [
        "--channel-profile",
        profile,
        "--success-release-file",
        success_release_path,
    ];
    let inc_relays = [relay_payload_for("inc0"), relay_payload_for("inc1")];
    let joiner_relay = relay_payload_for("joiner");
    let mut inc0 = spawn_client(
        &ClientSpec {
            name: "inc0",
            server_url: &server_url,
            game_name,
            join_code: None,
            peers: 3,
            exchange: true,
            relay_payload: Some(&inc_relays[0]),
            extra_args: &incumbent_args,
        },
        workdir.path(),
    );
    let created = inc0.await_event("room_created", EVENT_TIMEOUT).await;
    let room_code = str_field(&created, "room_code").to_string();

    let mut inc1 = spawn_client(
        &ClientSpec {
            name: "inc1",
            server_url: &server_url,
            game_name,
            join_code: Some(&room_code),
            peers: 3,
            exchange: true,
            relay_payload: Some(&inc_relays[1]),
            extra_args: &incumbent_args,
        },
        workdir.path(),
    );
    let mut leaver = spawn_client(
        &ClientSpec {
            name: "leaver",
            server_url: &server_url,
            game_name,
            join_code: Some(&room_code),
            peers: 3,
            exchange: false,
            relay_payload: None,
            extra_args: &["--leave-on-game-start"],
        },
        workdir.path(),
    );

    // The seat-holder fills the room (finalizing it), observes GameStarting,
    // and exits cleanly without ever pairing.
    let leaver_code = leaver.drain_to_exit(CLIENT_EXIT_TIMEOUT).await;
    assert_eq!(
        leaver_code,
        0,
        "the seat-holder must exit 0;\n{}",
        leaver.diagnostics()
    );

    // Deterministic pre-join gate on BOTH incumbents. The events have no
    // fixed relative order (hence `await_event_or_recorded`):
    //  - `p2p_pair_connected`: the incumbent mesh pair is live;
    //  - `player_left`: the seat is free server-side (the broadcast is
    //    enqueued only after the removal is committed);
    //  - `transport_status_sent`: this incumbent's own report left the
    //    process. A client-side send alone is NOT a happens-before for
    //    server-side processing (it can still be in flight on another
    //    socket), hence the next two gates;
    //  - `peer_transport_status`: the server processed the OTHER incumbent's
    //    report and fanned it out over the current membership (the only
    //    possible pre-join reporter is the other incumbent — the seat-holder
    //    never reports, asserted below). Both incumbents observing this
    //    proves both reports were fully processed BEFORE the joiner exists,
    //    so the joiner observing ZERO peer_transport_status (asserted below)
    //    is deterministic;
    //  - `game_data_received`: likewise, the server processed the OTHER
    //    incumbent's relay payload (the only possible pre-join sender) and
    //    fanned it out, so the joiner can never receive incumbent GameData.
    let readiness = await_client_observations([
        await_incumbent_pre_join(&mut inc0),
        await_incumbent_pre_join(&mut inc1),
    ])
    .await;
    assert!(
        readiness.iter().all(|ready| *ready),
        "pre-join incumbent gates failed ({readiness:?}); inc0: {}; inc1: {}",
        inc0.diagnostics(),
        inc1.diagnostics(),
    );
    let pre_join_status_counts = [
        events_named(&inc0.events, "transport_status_sent").len(),
        events_named(&inc1.events, "transport_status_sent").len(),
    ];

    // The late joiner fills the freed seat of the running session. Its
    // `--relay-payload` exercises the late-join probe arming (and the waiver
    // of the relay-receive expectation: nothing pre-join is ever replayed).
    let mut joiner = spawn_client(
        &ClientSpec {
            name: "joiner",
            server_url: &server_url,
            game_name,
            join_code: Some(&room_code),
            peers: 3,
            exchange: true,
            relay_payload: Some(&joiner_relay),
            extra_args: &joiner_args,
        },
        workdir.path(),
    );

    // Hold all three live clients after their complete success criteria so no
    // sibling teardown can race the status-fan-out oracle below. Once every
    // process has reported the barrier, release them together; assertions use
    // each log's pre-PlayerLeft scenario window.
    let completion = await_client_observations([
        await_client_success(&mut inc0),
        await_client_success(&mut inc1),
        await_client_success(&mut joiner),
    ])
    .await;
    assert!(
        completion.iter().all(|complete| *complete),
        "late-join success gates failed ({completion:?}); inc0: {}; inc1: {}; joiner: {}",
        inc0.diagnostics(),
        inc1.diagnostics(),
        joiner.diagnostics(),
    );
    for incumbent in [&mut inc0, &mut inc1] {
        for name in ["channel_message", "channel_message_sent"] {
            await_event_count(incumbent, name, 6, EVENT_TIMEOUT).await;
        }
    }
    let held_incumbent_statuses = [
        transport_status_sequence(&inc0.events, "inc0"),
        transport_status_sequence(&inc1.events, "inc1"),
    ];
    let held_joiner_statuses = transport_status_sequence(&joiner.events, "joiner");
    for (who, statuses) in [
        ("inc0", &held_incumbent_statuses[0]),
        ("inc1", &held_incumbent_statuses[1]),
        ("joiner", &held_joiner_statuses),
    ] {
        assert_eq!(
            statuses.last(),
            Some(&true),
            "{who}: the held success barrier requires final connected status: {statuses:?}"
        );
    }
    await_event_count(
        &mut inc0,
        "peer_transport_status",
        held_incumbent_statuses[1].len() + held_joiner_statuses.len(),
        EVENT_TIMEOUT,
    )
    .await;
    await_event_count(
        &mut inc1,
        "peer_transport_status",
        held_incumbent_statuses[0].len() + held_joiner_statuses.len(),
        EVENT_TIMEOUT,
    )
    .await;
    await_event_count(
        &mut joiner,
        "peer_transport_status",
        held_incumbent_statuses[0].len() - pre_join_status_counts[0]
            + held_incumbent_statuses[1].len()
            - pre_join_status_counts[1],
        EVENT_TIMEOUT,
    )
    .await;
    assert_eq!(
        transport_status_sequence(&inc0.events, "inc0"),
        held_incumbent_statuses[0],
        "inc0: transport status changed while the success gate held"
    );
    assert_eq!(
        transport_status_sequence(&inc1.events, "inc1"),
        held_incumbent_statuses[1],
        "inc1: transport status changed while the success gate held"
    );
    assert_eq!(
        transport_status_sequence(&joiner.events, "joiner"),
        held_joiner_statuses,
        "joiner: transport status changed while the success gate held"
    );
    std::fs::write(&success_release_file, b"release")
        .expect("release late-join clients after every success barrier");
    for client in [&mut inc0, &mut inc1, &mut joiner] {
        drain_expect_success(client).await;
    }

    let inc_ids = [
        player_id_of(&inc0.events, "inc0"),
        player_id_of(&inc1.events, "inc1"),
    ];
    let leaver_id = player_id_of(&leaver.events, "leaver");
    let joiner_id = player_id_of(&joiner.events, "joiner");
    // The incumbents' first PlayerLeft is the deliberate pre-join seat-holder
    // departure; their second is live-session teardown. The late joiner never
    // saw the seat-holder, so its first PlayerLeft is teardown.
    let incumbent_windows = [
        before_nth_event(&inc0.events, "player_left", 2),
        before_nth_event(&inc1.events, "player_left", 2),
    ];
    let joiner_window = before_nth_event(&joiner.events, "player_left", 1);
    let incumbent_transport_statuses = [
        transport_status_sequence(incumbent_windows[0], "inc0"),
        transport_status_sequence(incumbent_windows[1], "inc1"),
    ];
    let joiner_transport_statuses = transport_status_sequence(joiner_window, "joiner");
    assert_eq!(
        incumbent_transport_statuses, held_incumbent_statuses,
        "incumbent transport status must stay stable through the pre-teardown window"
    );
    assert_eq!(
        joiner_transport_statuses, held_joiner_statuses,
        "joiner transport status must stay stable through the pre-teardown window"
    );
    let distinct: BTreeSet<&str> = [
        inc_ids[0].as_str(),
        inc_ids[1].as_str(),
        leaver_id.as_str(),
        joiner_id.as_str(),
    ]
    .into_iter()
    .collect();
    assert_eq!(distinct.len(), 4, "all four player ids must be distinct");

    // Seat-holder: it saw the start and authoritative plan, then produced ZERO
    // pairing traffic — no pairs, channels, outbound signals, or status report.
    single_event(&leaver.events, "game_starting", "leaver");
    session_plan(&leaver.events, "leaver", "mesh", 2);
    for name in [
        "p2p_pair_connected",
        "channel_open",
        "channel_message",
        "channel_message_sent",
        "signal_sent",
        "transport_status_sent",
        "fallback_engaged",
        "new_peer",
        // No --relay-payload: the seat-holder never sends GameData. (Whether
        // it RECEIVES the incumbents' payloads before departing is a race —
        // it exits at GameStarting while they send 250 ms later — so no
        // assertion is made about its game_data_received.)
        "game_data_sent",
    ] {
        assert!(
            events_named(&leaver.events, name).is_empty(),
            "leaver: a non-pairing seat-holder must emit no `{name}` events"
        );
    }

    // Joiner: RoomJoined reports the running session's Finalized state; the
    // GameStarting broadcast pre-dated the join and is never re-sent; the
    // pairing arrives as a fresh SessionPlan (never NewPeer) listing exactly
    // the two incumbents with UUID-glare initiate flags.
    let joined = single_event(&joiner.events, "room_joined", "joiner");
    assert_eq!(
        str_field(joined, "lobby_state"),
        "finalized",
        "the late joiner must observe the room's Finalized state on entry"
    );
    assert!(
        events_named(&joiner.events, "game_starting").is_empty(),
        "joiner: GameStarting is never re-broadcast for a late join"
    );
    assert!(
        events_named(&joiner.events, "new_peer").is_empty(),
        "joiner: the joiner's pairing is its SessionPlan, never NewPeer"
    );
    let joiner_plan = session_plan(&joiner.events, "joiner", "mesh", 2);
    let joiner_pairs: BTreeMap<String, bool> =
        plan_peers(joiner_plan, "joiner").into_iter().collect();
    let joiner_plan_ids: BTreeSet<&str> = joiner_pairs.keys().map(String::as_str).collect();
    let incumbent_ids: BTreeSet<&str> = inc_ids.iter().map(String::as_str).collect();
    assert_eq!(
        joiner_plan_ids, incumbent_ids,
        "joiner: the late-join plan lists exactly the two incumbents"
    );
    for (peer_id, initiate) in &joiner_pairs {
        assert_eq!(
            *initiate,
            uuid_of(&joiner_id) < uuid_of(peer_id),
            "joiner: initiate toward {peer_id} must follow the UUID glare rule"
        );
    }
    // Pre-join reports are never replayed. The generation-fenced authoritative
    // refresh does, however, rebuild each incumbent's retained pair and emits
    // at least one real false/true transition after the joiner is present.
    // The joiner must observe every reporter-local transition after the
    // pre-join initial `true`; this exact correlation permits legitimate
    // teardown ordering without hiding a dropped server fan-out.
    let mut joiner_statuses = BTreeMap::new();
    for (index, peer) in inc_ids.iter().map(String::as_str).enumerate() {
        let reporter_statuses = &incumbent_transport_statuses[index];
        assert!(
            reporter_statuses.len() >= pre_join_status_counts[index] + 2,
            "inc{index}: the retained pair rebuild must add false/true after the captured pre-join prefix: {reporter_statuses:?}"
        );
        let post_join = &reporter_statuses[pre_join_status_counts[index]..];
        assert_eq!(
            post_join.first(),
            Some(&false),
            "inc{index}: retained-pair replacement must first report disconnected: {post_join:?}"
        );
        assert_eq!(
            post_join.last(),
            Some(&true),
            "inc{index}: retained-pair replacement must converge connected: {post_join:?}"
        );
        joiner_statuses.insert(peer, post_join.to_vec());
    }
    assert_peer_status_sequences(joiner_window, "joiner", &joiner_statuses);
    assert_transport_status_true(joiner_window, "joiner");
    assert_pair_connected_exactly(&joiner.events, "joiner", &incumbent_ids);
    assert_exchange_received_from(&joiner.events, "joiner", &incumbent_ids);
    assert_exchange_sent_to(&joiner.events, "joiner", &incumbent_ids);
    // The late-join relay probe fired exactly once (armed on ENTRY — the
    // GameStarting trigger pre-dates the join and never re-fires), and the
    // joiner received NO GameData: the incumbents' payloads were fanned out
    // before the join (harness-gated above) and are never replayed — this
    // also exercises the client's late-join relay-receive waiver, without
    // which the joiner could never exit 0 here.
    single_event(&joiner.events, "game_data_sent", "joiner");
    assert!(
        events_named(&joiner.events, "game_data_received").is_empty(),
        "joiner: GameData fanned out before the join is never replayed"
    );

    // Incumbents: one finalize-time plan and one authoritative late-join
    // replacement plan (never an additive NewPeer), then pairs + the full
    // matrix with {other incumbent, joiner} only. The retained-pair rebuild
    // produces a local true/false/true sequence and the same post-join
    // false/true fan-out from the other incumbent. Each observer's expected
    // sequence is derived from the reporter's local sequence so legitimate
    // teardown transitions remain exact rather than being ignored.
    for (index, incumbent) in [(0_usize, &inc0), (1_usize, &inc1)] {
        let who = ["inc0", "inc1"][index];
        let my_id = inc_ids[index].as_str();
        let other_id = inc_ids[1 - index].as_str();

        let plans = events_named(&incumbent.events, "session_plan");
        assert_eq!(
            plans.len(),
            2,
            "{who}: finalize and late join each require one plan"
        );
        for plan in &plans {
            assert_eq!(str_field(plan, "topology"), "mesh", "{who} plan topology");
            assert_eq!(
                str_field(plan, "transport"),
                "webrtc",
                "{who} plan transport"
            );
            assert_eq!(str_field(plan, "fallback"), "relay", "{who} plan fallback");
            assert_eq!(
                plan_peers(plan, who).len(),
                2,
                "{who}: each plan has two peers"
            );
        }
        let initial_plan_ids: BTreeSet<String> = plan_peers(plans[0], who)
            .into_iter()
            .map(|(id, _initiate)| id)
            .collect();
        let initial_plan_ids: BTreeSet<&str> =
            initial_plan_ids.iter().map(String::as_str).collect();
        assert_eq!(
            initial_plan_ids,
            BTreeSet::from([other_id, leaver_id.as_str()]),
            "{who}: the finalize-time plan lists the other incumbent and the seat-holder"
        );

        assert!(
            events_named(&incumbent.events, "new_peer").is_empty(),
            "{who}: authoritative plans replace additive NewPeer deltas"
        );
        let refreshed_pairs: BTreeMap<String, bool> =
            plan_peers(plans[1], who).into_iter().collect();
        let refreshed_ids: BTreeSet<&str> = refreshed_pairs.keys().map(String::as_str).collect();
        assert_eq!(
            refreshed_ids,
            BTreeSet::from([other_id, joiner_id.as_str()]),
            "{who}: refreshed plan must replace the departed seat-holder with the joiner"
        );
        let initiate_joiner = refreshed_pairs[&joiner_id];
        assert_eq!(
            initiate_joiner,
            uuid_of(my_id) < uuid_of(&joiner_id),
            "{who}: refreshed plan must follow the UUID glare rule"
        );
        assert_eq!(
            initiate_joiner, !joiner_pairs[my_id],
            "{who}: refreshed plan must be antisymmetric to the joiner's flag"
        );

        let live_pairs: BTreeSet<&str> = BTreeSet::from([other_id, joiner_id.as_str()]);
        assert_pair_connected_exactly(&incumbent.events, who, &live_pairs);
        let replan_at = incumbent
            .events
            .iter()
            .enumerate()
            .filter(|(_, event)| event["event"] == "session_plan")
            .nth(1)
            .map(|(index, _)| index)
            .expect("the authoritative replacement plan is present");
        let original_pair = BTreeSet::from([other_id]);
        assert_exchange_received_from(&incumbent.events[..replan_at], who, &original_pair);
        assert_exchange_sent_to(&incumbent.events[..replan_at], who, &original_pair);
        assert_exchange_received_from(&incumbent.events[replan_at..], who, &live_pairs);
        assert_exchange_sent_to(&incumbent.events[replan_at..], who, &live_pairs);
        assert_transport_status_true(incumbent_windows[index], who);
        let expected_reports: BTreeMap<&str, Vec<bool>> = BTreeMap::from([
            (other_id, incumbent_transport_statuses[1 - index].clone()),
            (joiner_id.as_str(), joiner_transport_statuses.clone()),
        ]);
        assert_peer_status_sequences(incumbent_windows[index], who, &expected_reports);

        // Relay floor across the join boundary: one send, and exactly the
        // other incumbent's payload (pre-join) plus the late joiner's
        // (post-join — its receipt is part of this incumbent's exit
        // criteria, so asserting it is deterministic, and it proves the
        // late-join probe's payload actually reached the running session).
        let expected_relay: BTreeMap<&str, &str> = BTreeMap::from([
            (other_id, inc_relays[1 - index].as_str()),
            (joiner_id.as_str(), joiner_relay.as_str()),
        ]);
        assert_relay_floor_traffic(&incumbent.events, who, &expected_relay);

        // The first departure each incumbent observes is the seat-holder's.
        let departures = events_named(&incumbent.events, "player_left");
        assert!(
            !departures.is_empty(),
            "{who}: must observe the seat-holder's departure"
        );
        assert_eq!(
            str_field(departures[0], "player_id"),
            leaver_id,
            "{who}: the first departure must be the seat-holder"
        );
    }

    let final_generation = joiner_plan["generation"].clone();
    for (client, original_peer) in [
        (&inc0, Some(inc_ids[1].as_str())),
        (&inc1, Some(inc_ids[0].as_str())),
        (&joiner, None),
    ] {
        let plans = events_named(&client.events, "session_plan");
        let final_plan = plans.last().unwrap();
        assert_eq!(final_plan["generation"], final_generation);
        let final_peers: BTreeSet<_> = plan_peers(final_plan, &client.name)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let final_plan_at = client
            .events
            .iter()
            .rposition(|event| event["event"] == "session_plan")
            .unwrap();
        let phases = if let Some(peer) = original_peer {
            vec![
                (
                    &client.events[..final_plan_at],
                    BTreeSet::from([peer.to_string()]),
                ),
                (&client.events[final_plan_at..], final_peers),
            ]
        } else {
            vec![(client.events.as_slice(), final_peers)]
        };
        let mut initial_physical_generations = BTreeMap::new();
        for (phase, peers) in phases {
            let opened = events_named(phase, "channel_open");
            let expected: BTreeSet<_> = peers
                .iter()
                .flat_map(|peer| labels.iter().map(move |label| (peer.as_str(), *label)))
                .collect();
            let actual: BTreeSet<_> = opened
                .iter()
                .map(|event| (str_field(event, "peer"), str_field(event, "label")))
                .collect();
            assert_eq!(actual, expected, "{}: exact required channels", client.name);
            assert_eq!(opened.len(), expected.len());
            for event in opened {
                let key = (
                    str_field(event, "peer").to_string(),
                    str_field(event, "label").to_string(),
                );
                let generation = event["generation"].as_u64().unwrap();
                if let Some(previous) = initial_physical_generations.insert(key, generation) {
                    assert!(
                        generation > previous,
                        "retained pair must use a fresh physical link"
                    );
                }
            }
        }
    }

    // The original incumbent link contributes four receipts. The refreshed
    // three-member mesh contributes twelve receipts on its fresh links.
    let total_received: usize = [&inc0.events, &inc1.events, &joiner.events]
        .into_iter()
        .map(|events| events_named(events, "channel_message").len())
        .sum();
    assert_eq!(
        total_received, 16,
        "4 original-link receipts + 12 refreshed-mesh receipts = 16 receive events"
    );
}

/// Scenario 9 (see the module docs): `--max-players` above the ready barrier
/// leaves an open seat in the finalized room, and a late joiner seat-fills the
/// running session over the v2 relay floor (issue #451).
///
/// RED-GREEN: without `--max-players 3` the room caps exactly at `--peers`,
/// the joiner is rejected `ROOM_FULL`, and the run fails (verified: FAIL in
/// 45 s — the joiner never seats); with the flag the scenario passes in ~1 s.
#[tokio::test(flavor = "multi_thread")]
async fn seat_fill_join_into_open_capacity_finalized_room_v2_relay_floor() {
    let _serial = acquire_serial().await;
    let server = spawn_server("relay").await;
    // Pure v2 on the legacy endpoint is the cheapest lane that proves the
    // seat fill: the relay floor stores no sticky session plan, so the
    // running session stays admissible to every joiner (the capability gate
    // for non-relay plans cannot reject).
    let server_url = server.v2_ws_url();
    let workdir = tempfile::tempdir().expect("create client workdir");
    let success_release_file = workdir.path().join("release-seat-fill-clients");
    let success_release_path = success_release_file
        .to_str()
        .expect("temporary success-release path is UTF-8");
    assert!(
        !success_release_file.exists(),
        "success release path must start absent"
    );

    // Creator: a 3-seat room with a 2-member ready barrier. The room
    // finalizes at 2/3 seats when the all-ready toggle fires, so the third
    // seat stays open WITHOUT any prior departure — the shape that requires
    // `--max-players`: with the default capacity (exactly `--peers`) the
    // joiner would be rejected `ROOM_FULL`. The incumbents stay seated until
    // the joiner has arrived (`--expect-total-peers 3`), so every member is
    // live when the joiner's entry-armed relay payload fans out.
    let incumbent_args = [
        "--protocol-version",
        "2",
        "--expect-total-peers",
        "3",
        "--success-release-file",
        success_release_path,
    ];
    let creator_relay = relay_payload_for("c0");
    let mut creator = spawn_client(
        &ClientSpec {
            name: "c0",
            server_url: &server_url,
            game_name: "interop-seatfill",
            join_code: None,
            peers: 2,
            exchange: false,
            relay_payload: Some(&creator_relay),
            extra_args: &[
                "--max-players",
                "3",
                "--protocol-version",
                "2",
                "--expect-total-peers",
                "3",
                "--success-release-file",
                success_release_path,
            ],
        },
        workdir.path(),
    );
    let created = creator.await_event("room_created", EVENT_TIMEOUT).await;
    let room_code = str_field(&created, "room_code").to_string();

    let c1_relay = relay_payload_for("c1");
    let mut c1 = spawn_client(
        &ClientSpec {
            name: "c1",
            server_url: &server_url,
            game_name: "interop-seatfill",
            join_code: Some(&room_code),
            peers: 2,
            exchange: false,
            relay_payload: Some(&c1_relay),
            extra_args: &incumbent_args,
        },
        workdir.path(),
    );

    // Deterministic pre-join gate: both incumbents processed GameStarting, so
    // the room is Finalized server-side (the broadcast is enqueued after the
    // state transition commits) and every later join is a seat fill.
    for incumbent in [&mut creator, &mut c1] {
        incumbent.await_event("game_starting", EVENT_TIMEOUT).await;
    }

    // The joiner fills the open seat of the running session. GameStarting
    // pre-dates the join and is never re-fired, so its relay probe is armed
    // on ENTRY; as a late joiner it waives pre-join relay receptions, so its
    // own send completes its criteria.
    let joiner_relay = relay_payload_for("c2");
    let mut joiner = spawn_client(
        &ClientSpec {
            name: "c2",
            server_url: &server_url,
            game_name: "interop-seatfill",
            join_code: Some(&room_code),
            peers: 2,
            exchange: false,
            relay_payload: Some(&joiner_relay),
            extra_args: &[
                "--protocol-version",
                "2",
                "--success-release-file",
                success_release_path,
            ],
        },
        workdir.path(),
    );

    // Hold all three at their success barrier. The incumbents' criteria do
    // NOT provide a happens-before for RECEIVING the joiner's payload (their
    // relay-receive bar is `--peers - 1` senders, met by the sibling alone,
    // and the joiner's criteria follow its send, not their receipts), so
    // receiving the full final-membership traffic is made an explicit
    // precondition of the release barrier below.
    for client in [&mut creator, &mut c1, &mut joiner] {
        client
            .await_event("success_criteria_met", CLIENT_EXIT_TIMEOUT)
            .await;
    }
    for client in [&mut creator, &mut c1] {
        while events_named(&client.events, "game_data_received").len() < 2 {
            client
                .await_event("game_data_received", EVENT_TIMEOUT)
                .await;
        }
    }
    std::fs::write(&success_release_file, b"release").expect("release seat-fill clients together");
    for client in [&mut creator, &mut c1, &mut joiner] {
        drain_expect_success(client).await;
    }

    let ids = [
        player_id_of(&creator.events, "c0"),
        player_id_of(&c1.events, "c1"),
        player_id_of(&joiner.events, "c2"),
    ];
    let distinct: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
    assert_eq!(distinct.len(), 3, "player ids must be distinct: {ids:?}");

    // Joiner: entry reports the running session's Finalized state; the
    // GameStarting broadcast pre-dated the join and is never re-sent; the
    // entry-armed probe sends exactly once.
    let joined = single_event(&joiner.events, "room_joined", "c2");
    assert_eq!(
        str_field(joined, "lobby_state"),
        "finalized",
        "the seat-filling joiner must observe the room's Finalized state on entry"
    );
    assert!(
        events_named(&joiner.events, "game_starting").is_empty(),
        "joiner: GameStarting is never re-broadcast for a seat fill"
    );
    assert_eq!(
        events_named(&joiner.events, "game_data_sent").len(),
        1,
        "joiner: the entry-armed relay probe sends exactly once"
    );

    // Incumbents: exactly one start; the seat fill is the only post-start
    // membership event; and there are NO error frames — guarding the issue
    // #449 stale-latch class: any post-finalize StartGame re-issue would
    // draw INVALID_ROOM_STATE (the room is already Finalized) and surface
    // here as a non-fatal `error` event.
    for (client, other) in [(&creator, 1usize), (&c1, 0usize)] {
        let log = &client.events;
        let start_index = log
            .iter()
            .position(|event| event.get("event").and_then(Value::as_str) == Some("game_starting"))
            .expect("the incumbent started the session exactly once");
        assert_eq!(
            events_named(log, "game_starting").len(),
            1,
            "{}: the room starts exactly once;\n{}",
            client.name,
            client.diagnostics()
        );
        // The incumbent's lobby-phase sibling join precedes the start; the
        // seat fill is the only post-start join.
        let post_start_joins: Vec<&Value> = log[start_index + 1..]
            .iter()
            .filter(|event| event.get("event").and_then(Value::as_str) == Some("peer_joined"))
            .collect();
        assert_eq!(
            post_start_joins.len(),
            1,
            "{}: the seat fill is the only post-start join;\n{}",
            client.name,
            client.diagnostics()
        );
        assert_eq!(
            str_field(post_start_joins[0], "player_id"),
            ids[2],
            "{}: the joined member must be the joiner",
            client.name
        );
        let window = scenario_window(log);
        assert!(
            events_named(window, "error").is_empty(),
            "{}: a running seat-filled session must produce no error frames;\n{}",
            client.name,
            client.diagnostics()
        );
        // The relay floor carries both siblings' payloads across the FINAL
        // membership: the other incumbent's post-start payload and the
        // joiner's entry payload (sent while the incumbents were held live).
        let received: BTreeSet<&str> = events_named(window, "game_data_received")
            .into_iter()
            .map(|event| str_field(event, "from"))
            .collect();
        let expected: BTreeSet<&str> = [ids[other].as_str(), ids[2].as_str()].into_iter().collect();
        assert_eq!(
            received,
            expected,
            "{}: the relay floor must deliver both siblings' payloads across the final \
             membership;\n{}",
            client.name,
            client.diagnostics()
        );
    }
    // The joiner waived pre-join receptions (nothing is replayed); whether
    // the incumbents' payloads landed before or after its entry is a spawn
    // race, so no reception assertion is made for it (mirroring scenario 4).
}

/// #1889 acceptance: a finalized relay room promotes to a fresh mesh
/// generation over the original sockets, then exchanges new inputs on real
/// WebRTC data channels while every player and room identity stays fixed.
#[tokio::test(flavor = "multi_thread")]
async fn relay_room_promotes_to_mesh_and_exchanges_on_live_webrtc() {
    let _serial = acquire_serial().await;
    let server = spawn_server("mesh").await;
    let workdir = tempfile::tempdir().expect("create promotion workdir");
    let release_file = workdir.path().join("release-successful-clients");
    let release_path = release_file
        .to_str()
        .expect("temporary success-release path is UTF-8");
    let v3_url = server.v3_ws_url();
    let v2_url = server.v2_ws_url();
    let game_name = "interop-promotion";
    let a_payload = relay_payload_for("promote-a");
    let b_payload = relay_payload_for("promote-b");
    let legacy_payload = relay_payload_for("promote-legacy");
    let a_args = [
        "--promote-mesh-on-peer-leave",
        "--success-release-file",
        release_path,
    ];
    let b_args = ["--success-release-file", release_path];
    let legacy_args = [
        "--protocol-version",
        "2",
        "--success-release-file",
        release_path,
    ];

    let mut a = spawn_client(
        &ClientSpec {
            name: "promote-a",
            server_url: &v3_url,
            game_name,
            join_code: None,
            peers: 3,
            exchange: true,
            relay_payload: Some(&a_payload),
            extra_args: &a_args,
        },
        workdir.path(),
    );
    let created = a.await_event("room_created", EVENT_TIMEOUT).await;
    let room_code = str_field(&created, "room_code").to_string();
    let mut b = spawn_client(
        &ClientSpec {
            name: "promote-b",
            server_url: &v3_url,
            game_name,
            join_code: Some(&room_code),
            peers: 3,
            exchange: true,
            relay_payload: Some(&b_payload),
            extra_args: &b_args,
        },
        workdir.path(),
    );
    let mut legacy = spawn_client(
        &ClientSpec {
            name: "promote-legacy",
            server_url: &v2_url,
            game_name,
            join_code: Some(&room_code),
            peers: 3,
            exchange: false,
            relay_payload: Some(&legacy_payload),
            extra_args: &legacy_args,
        },
        workdir.path(),
    );

    let a_joined = a
        .await_event_or_recorded("room_joined", EVENT_TIMEOUT)
        .await;
    let b_joined = b
        .await_event_or_recorded("room_joined", EVENT_TIMEOUT)
        .await;
    let legacy_joined = legacy
        .await_event_or_recorded("room_joined", EVENT_TIMEOUT)
        .await;
    let a_id = str_field(&a_joined, "player_id").to_string();
    let b_id = str_field(&b_joined, "player_id").to_string();
    let legacy_id = str_field(&legacy_joined, "player_id").to_string();
    assert_eq!(
        str_field(&a_joined, "room_id"),
        str_field(&b_joined, "room_id"),
        "the promoted pair must keep the original room id"
    );

    let mut relay_generations = Vec::new();
    for (client, who) in [(&mut a, "promote-a"), (&mut b, "promote-b")] {
        client
            .await_event_or_recorded("game_starting", EVENT_TIMEOUT)
            .await;
        let relay_plan = await_event_matching(
            client,
            "session_plan",
            |event| event["topology"] == "relay",
            EVENT_TIMEOUT,
        )
        .await;
        relay_session_plan(&client.events, who);
        assert_eq!(str_field(&relay_plan, "transport"), "relay");
        relay_generations.push(str_field(&relay_plan, "generation").to_string());
    }
    assert_eq!(
        relay_generations[0], relay_generations[1],
        "both relay plans share one authoritative generation"
    );
    let relay_generation = relay_generations[0].clone();
    legacy
        .await_event_or_recorded("game_starting", EVENT_TIMEOUT)
        .await;

    let expected_a: BTreeSet<String> = BTreeSet::from([b_id.clone(), legacy_id.clone()]);
    let expected_b: BTreeSet<String> = BTreeSet::from([a_id.clone(), legacy_id.clone()]);
    let expected_legacy: BTreeSet<String> = BTreeSet::from([a_id.clone(), b_id.clone()]);
    await_relay_receipts(&mut a, &expected_a, "promote-a").await;
    await_relay_receipts(&mut b, &expected_b, "promote-b").await;
    await_relay_receipts(&mut legacy, &expected_legacy, "promote-legacy").await;
    assert_relay_floor_traffic(
        &a.events,
        "promote-a",
        &BTreeMap::from([
            (b_id.as_str(), b_payload.as_str()),
            (legacy_id.as_str(), legacy_payload.as_str()),
        ]),
    );
    assert_relay_floor_traffic(
        &b.events,
        "promote-b",
        &BTreeMap::from([
            (a_id.as_str(), a_payload.as_str()),
            (legacy_id.as_str(), legacy_payload.as_str()),
        ]),
    );
    assert_relay_floor_traffic(
        &legacy.events,
        "promote-legacy",
        &BTreeMap::from([
            (a_id.as_str(), a_payload.as_str()),
            (b_id.as_str(), b_payload.as_str()),
        ]),
    );
    // Capture each survivor's authoritative v3 epoch before promotion. No
    // join, rejoin, or departure event for that UUID follows the promotion,
    // so the incarnation cannot change.
    let epoch_a = events_named(&b.events, "game_data_received")
        .into_iter()
        .find(|event| event["from"] == a_id)
        .and_then(|event| event["epoch"].as_u64())
        .expect("promote-b must observe promote-a's v3 relay epoch");
    let epoch_b = events_named(&a.events, "game_data_received")
        .into_iter()
        .find(|event| event["from"] == b_id)
        .and_then(|event| event["epoch"].as_u64())
        .expect("promote-a must observe promote-b's v3 relay epoch");
    assert_ne!(epoch_a, 0);
    assert_ne!(epoch_b, 0);

    legacy.terminate().await;
    for client in [&mut a, &mut b] {
        await_event_matching(
            client,
            "player_left",
            |event| event["player_id"] == legacy_id,
            EVENT_TIMEOUT,
        )
        .await;
    }
    let requested =
        await_event_matching(&mut a, "mesh_promotion_requested", |_| true, EVENT_TIMEOUT).await;
    let operation_id = str_field(&requested, "operation_id").to_string();
    let mesh_plan_a = await_event_matching(
        &mut a,
        "session_plan",
        |event| event["topology"] == "mesh",
        EVENT_TIMEOUT,
    )
    .await;
    let mesh_plan_b = await_event_matching(
        &mut b,
        "session_plan",
        |event| event["topology"] == "mesh",
        EVENT_TIMEOUT,
    )
    .await;
    let accepted =
        await_event_matching(&mut a, "mesh_promotion_accepted", |_| true, EVENT_TIMEOUT).await;
    let accepted_generation = str_field(&accepted, "generation").to_string();
    assert!(
        !accepted_generation.is_empty()
            && accepted_generation != "00000000-0000-0000-0000-000000000000",
        "the accepted promotion must carry a fresh non-nil generation"
    );
    assert_eq!(
        str_field(&mesh_plan_a, "generation"),
        accepted_generation,
        "promote-a mesh plan must use the accepted generation"
    );
    assert_eq!(
        str_field(&mesh_plan_b, "generation"),
        accepted_generation,
        "promote-b mesh plan must use the accepted generation"
    );
    assert_ne!(
        accepted_generation, relay_generation,
        "the promoted generation must differ from the relay generation"
    );
    assert_ne!(operation_id, "", "promotion operation id");
    assert!(
        events_named(&b.events, "mesh_promotion_requested").is_empty(),
        "only the requester sends a promotion request"
    );
    assert!(
        events_named(&a.events, "mesh_promotion_refused").is_empty(),
        "a capable pair must not receive a refusal"
    );

    let mesh_peers_a = plan_peers(&mesh_plan_a, "promote-a");
    let mesh_peers_b = plan_peers(&mesh_plan_b, "promote-b");
    assert_eq!(
        mesh_peers_a
            .iter()
            .map(|(peer, _)| peer.as_str())
            .collect::<Vec<_>>(),
        vec![b_id.as_str()]
    );
    assert_eq!(
        mesh_peers_b
            .iter()
            .map(|(peer, _)| peer.as_str())
            .collect::<Vec<_>>(),
        vec![a_id.as_str()]
    );
    assert_ne!(
        mesh_peers_a[0].1, mesh_peers_b[0].1,
        "exactly one side of the mesh pair must offer"
    );
    for (plan, who) in [(&mesh_plan_a, "promote-a"), (&mesh_plan_b, "promote-b")] {
        assert_eq!(str_field(plan, "transport"), "webrtc", "{who} transport");
        assert_eq!(str_field(plan, "fallback"), "relay", "{who} fallback");
        assert!(
            plan.get("host").is_some_and(Value::is_null),
            "{who}: promoted mesh plan must not name a host"
        );
        assert_eq!(
            plan.get("ice_servers_count").and_then(Value::as_u64),
            Some(0),
            "{who}: the no-STUN server yields no ICE servers"
        );
    }

    // The legacy input must have reached the original sockets over relay
    // before the promotion request; the later exchange must use the new
    // direct channels.
    let before_promotion = before_nth_event(&a.events, "mesh_promotion_requested", 1);
    let legacy_relay = events_named(before_promotion, "game_data_received")
        .into_iter()
        .find(|event| event["from"] == legacy_id)
        .unwrap_or_else(|| panic!("promote-a: missing the pre-promotion legacy relay input"));
    assert_eq!(
        legacy_relay["payload"]["relay_msg"], legacy_payload,
        "the original relay input must arrive unchanged"
    );

    for (client, peer) in [(&mut a, &b_id), (&mut b, &a_id)] {
        await_event_matching(
            client,
            "p2p_pair_connected",
            |event| event["peer"] == *peer,
            EVENT_TIMEOUT,
        )
        .await;
        await_event_matching(
            client,
            "peer_transport_status",
            |event| event["peer"] == *peer && event["connected"] == true,
            EVENT_TIMEOUT,
        )
        .await;
        for label in [RELIABLE, UNRELIABLE] {
            await_event_matching(
                client,
                "channel_message",
                |event| event["peer"] == *peer && event["label"] == label,
                EVENT_TIMEOUT,
            )
            .await;
            await_event_matching(
                client,
                "channel_message_sent",
                |event| event["peer"] == *peer && event["label"] == label,
                EVENT_TIMEOUT,
            )
            .await;
        }
    }

    for (client, who, peer) in [(&a, "promote-a", &b_id), (&b, "promote-b", &a_id)] {
        let peers = BTreeSet::from([peer.as_str()]);
        assert_pair_connected_exactly(&client.events, who, &peers);
        assert_exchange_received_from(&client.events, who, &peers);
        assert_exchange_sent_to(&client.events, who, &peers);
        assert_transport_status_true(&client.events, who);
        assert_peer_status_fan_out(
            &client.events,
            who,
            &BTreeMap::from([(peer.as_str(), true)]),
        );
        assert!(
            events_named(&client.events, "error").is_empty(),
            "{who}: promotion/exchange produced no error event"
        );
        assert_eq!(
            events_named(&client.events, "room_joined").len(),
            1,
            "{who}: the original room membership must not be rebuilt"
        );
        assert!(
            events_named(&client.events, "player_left")
                .iter()
                .all(|event| event["player_id"] != *peer),
            "{who}: the surviving peer must keep its original incarnation"
        );
    }

    std::fs::write(&release_file, b"release").expect("release successful clients");
    drain_expect_success(&mut a).await;
    drain_expect_success(&mut b).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_v2_v3_n3_relay_floor_with_reference_client() {
    let _serial = acquire_serial().await;
    // The server PREFERS mesh, but the upgrade ladder requires every member
    // to be v3-capable for any non-relay rung — the single pure-v2 member
    // (connected to the legacy `/v2/ws` endpoint, advertising no v3 fields)
    // forces the universal relay floor for the whole room.
    let run = run_three_clients(
        "mesh",
        "interop-mixed3",
        &[
            ClientConfig {
                exchange: false,
                relay: true,
                extra_args: &[],
                v2_endpoint: false,
            },
            ClientConfig {
                exchange: false,
                relay: true,
                extra_args: &["--protocol-version", "2"],
                v2_endpoint: true,
            },
            ClientConfig {
                exchange: false,
                relay: true,
                extra_args: &[],
                v2_endpoint: false,
            },
        ],
    )
    .await;
    const V2_MEMBER: usize = 1;

    for (index, who) in CLIENT_NAMES.iter().enumerate() {
        let full_log = &run.logs[index];

        // Negotiation result: the v2 member reports 2, the v3 members 3.
        let info = single_event(full_log, "protocol_info", who);
        let expected_version = if index == V2_MEMBER { 2 } else { 3 };
        assert_eq!(
            info.get("negotiated_version").and_then(Value::as_u64),
            Some(expected_version),
            "{who}: negotiated protocol version"
        );

        // Finalization is explicit for v3 even on the relay floor: v3 members
        // receive one authoritative Relay/Relay empty plan; v2 remains frozen.
        if index == V2_MEMBER {
            assert!(
                events_named(full_log, "session_plan").is_empty(),
                "{who}: v2 must never observe SessionPlan"
            );
        } else {
            relay_session_plan(full_log, who);
        }

        // No pairing or WebRTC activity ever happens — assert zero across the
        // FULL logs (not just the scenario window).
        for name in [
            "new_peer",
            "signal_sent",
            "signal_received",
            "p2p_pair_connected",
            "pc_state",
            "channel_open",
            "channel_message",
            "channel_message_sent",
            "transport_status_sent",
            "peer_transport_status",
            "fallback_engaged",
        ] {
            assert!(
                events_named(full_log, name).is_empty(),
                "{who}: a relay-floor room must produce no `{name}` events"
            );
        }

        // The v2-visible flow is intact: everyone observes GameStarting once
        // and the relay GameData matrix completes (each member's payload
        // reached both others over the WebSocket).
        single_event(full_log, "game_starting", who);
        assert_live_relay_floor(&run, index);
    }
}

/// Fail loudly (never skip) when the runner cannot serve the IPv6 ICE binds
/// this scenario needs.
///
/// The precondition applies the client's OWN selection rule rather than an
/// approximation of it, so "the harness says yes but the client says no" is
/// impossible; it then binds one of the resulting addresses to prove the
/// socket layer agrees with the interface table. Scenario 8's whole claim is
/// that a live path ran over IPv6, so a silent skip would report a green lane
/// that proved nothing.
fn require_ipv6_ice_interface() {
    let settings = EngineSettings {
        ip_family: IpFamily::Ipv6,
        ..EngineSettings::default()
    };
    let addrs = local_udp_addrs(settings).unwrap_or_else(|error| {
        panic!(
            "this scenario proves the IPv6 WebRTC data path and requires a usable IPv6 \
             interface, but the client's own selection rule found none: {error:#}. Enable \
             IPv6 on the runner (Linux: `sysctl net.ipv6.conf.lo.disable_ipv6=0`; \
             containers: run with IPv6 enabled). The lane must not be skipped silently."
        )
    });
    assert!(
        !addrs.is_empty(),
        "a successful selection is never empty; the client would have nothing to bind"
    );
    // Every one of them, not just the first: the client hands the whole vector
    // to the peer-connection builder, so an address that is enumerated but not
    // yet bindable — an IPv6 address still in duplicate-address detection, for
    // instance — would otherwise fail deep inside the child process with a
    // generic error, the very outcome this precondition exists to replace.
    for addr in &addrs {
        UdpSocket::bind(*addr).unwrap_or_else(|error| {
            panic!(
                "the client would bind {addr} for ICE, but this process cannot: \
                 {error}. The lane must not be skipped silently."
            )
        });
    }
}

/// Assert the no-STUN/no-TURN baseline selected a direct path.
/// Retain compatibility with legacy addressless peer-reflexive reports only
/// for this baseline. Both processes must advertise host-only candidates.
/// IPv6 requires concrete nominated IPv6 addresses. TURN requires relay/relay.
fn assert_baseline_direct_path(
    events: &[Value],
    peer_events: &[Value],
    who: &str,
    peer_id: &str,
    failure_context: &str,
) {
    validate_baseline_direct_path(events, peer_events, peer_id)
        .unwrap_or_else(|error| panic!("{who}: {error};\n{failure_context}"));
}

fn parse_concrete_unicast(raw: &str, field: &str) -> Result<IpAddr, String> {
    let address = raw
        .parse::<IpAddr>()
        .map_err(|error| format!("`{field}` is not an IP address ({error}): {raw}"))?;
    if address.is_unspecified() || address.is_multicast() {
        return Err(format!(
            "`{field}` must be a concrete unicast address, got {address}"
        ));
    }
    Ok(address)
}

fn validate_baseline_direct_path(
    events: &[Value],
    peer_events: &[Value],
    peer_id: &str,
) -> Result<(), String> {
    for (candidate_owner, candidate_events) in [("local", events), ("peer", peer_events)] {
        let advertised = events_named(candidate_events, "local_candidate");
        if advertised.is_empty() {
            return Err(format!(
                "{candidate_owner} advertised no candidate in the direct-path baseline"
            ));
        }
        for candidate in advertised {
            if candidate.get("candidate_type").and_then(Value::as_str) != Some("host") {
                return Err(format!(
                    "{candidate_owner} advertised a non-host candidate even though the \
                     baseline configures no STUN/TURN: {candidate}"
                ));
            }
            if candidate.get("protocol").and_then(Value::as_str) != Some("udp") {
                return Err(format!(
                    "{candidate_owner} advertised a non-UDP candidate in the UDP-only \
                     native baseline: {candidate}"
                ));
            }
            let address = candidate
                .get("address")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    format!("{candidate_owner} candidate has no address: {candidate}")
                })?;
            parse_concrete_unicast(address, "advertised candidate address")?;
        }
    }

    let selected = events_named(events, "selected_candidate_pair");
    if selected.len() != 1 {
        return Err(format!(
            "expected exactly one `selected_candidate_pair` event, got {}: {selected:?}",
            selected.len()
        ));
    }
    let selected = selected[0];
    if selected.get("peer").and_then(Value::as_str) != Some(peer_id) {
        return Err(format!(
            "the selected pair must belong to planned peer {peer_id}: {selected}"
        ));
    }
    if selected.get("local_candidate_type").and_then(Value::as_str) != Some("host") {
        return Err(format!(
            "the local side must be a host candidate: {selected}"
        ));
    }
    let remote_type = selected
        .get("remote_candidate_type")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("selected pair has no remote candidate type: {selected}"))?;
    if !matches!(remote_type, "host" | "prflx") {
        return Err(format!(
            "the no-STUN/no-TURN baseline requires a remote host or peer-reflexive \
             candidate, got {remote_type}: {selected}"
        ));
    }

    let local_address = selected
        .get("local_candidate_address")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("selected pair has no local address: {selected}"))?;
    parse_concrete_unicast(local_address, "local_candidate_address")?;
    match selected
        .get("remote_candidate_address")
        .and_then(Value::as_str)
    {
        Some(raw) => {
            parse_concrete_unicast(raw, "remote_candidate_address")?;
        }
        None if remote_type == "prflx" => {}
        None => {
            return Err(format!(
                "only rtc's peer-reflexive missing-registry shape may omit the remote \
                 address: {selected}"
            ));
        }
    }
    Ok(())
}

fn selected_pair_failure_context(
    who: &str,
    exit_code: i32,
    events: &[Value],
    diagnostics: &str,
) -> String {
    format!(
        "client {who} exit code: {exit_code}\n\
         emitted {} event(s): {}\n\
         selected candidate pairs: {:?}\n\
         advertised local ICE candidates: {:?}\n\
         {diagnostics}",
        events.len(),
        event_tags(events),
        events_named(events, "selected_candidate_pair"),
        advertised_candidates(events),
    )
}

#[test]
fn missing_selected_pair_reports_fully_drained_process_and_ice_evidence() {
    let events = vec![
        json!({
            "event": "local_candidate",
            "candidate_type": "host",
            "address": "192.0.2.7",
            "port": 49152
        }),
        json!({
            "event": "player_left"
        }),
        json!({
            "event": "exiting",
            "code": 0
        }),
    ];
    let run = ScenarioRun {
        ids: Vec::new(),
        logs: vec![events],
        diagnostics: vec!["stderr sentinel".to_owned()],
        exit_codes: vec![0],
    };
    let context = run.selected_pair_failure_context(0);

    assert!(context.contains("client c0 exit code: 0"), "{context}");
    assert!(
        context.contains("emitted 3 event(s): local_candidate, player_left, exiting"),
        "{context}"
    );
    assert!(
        context.contains("advertised local ICE candidates: [\"host 192.0.2.7:49152\"]"),
        "{context}"
    );
    assert!(context.contains("stderr sentinel"), "{context}");

    let failure = std::panic::catch_unwind(|| {
        assert_ipv6_host_path(run.window(0), "c0", "peer-id", &context);
    })
    .expect_err("the missing selected pair must fail its real assertion path");
    let message = failure
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| failure.downcast_ref::<&str>().copied())
        .expect("assertion panic must carry a string message");
    for required in [
        "expected one nominated pair, got 0",
        "client c0 exit code: 0",
        "local_candidate, player_left, exiting",
        "advertised local ICE candidates: [\"host 192.0.2.7:49152\"]",
        "stderr sentinel",
    ] {
        assert!(
            message.contains(required),
            "missing `{required}` in:\n{message}"
        );
    }
}

#[test]
fn addressless_peer_reflexive_shape_is_accepted_only_by_baseline_direct_oracle() {
    let local_events = vec![
        json!({
            "event": "local_candidate",
            "candidate_type": "host",
            "address": "192.0.2.7",
            "port": 49152,
            "protocol": "udp"
        }),
        json!({
            "event": "selected_candidate_pair",
            "peer": "peer-id",
            "local_candidate_type": "host",
            "remote_candidate_type": "prflx",
            "local_candidate_address": "192.0.2.7",
            "remote_candidate_address": null
        }),
    ];
    let peer_events = vec![json!({
        "event": "local_candidate",
        "candidate_type": "host",
        "address": "192.0.2.8",
        "port": 49153,
        "protocol": "udp"
    })];

    assert_baseline_direct_path(
        &local_events,
        &peer_events,
        "c0",
        "peer-id",
        "deterministic issue #337 shape",
    );

    assert!(
        validate_ipv6_direct_path(&local_events, "peer-id").is_err(),
        "the IPv6 oracle must reject this addressless legacy evidence"
    );
}

#[test]
fn baseline_direct_oracle_rejects_non_direct_or_incomplete_evidence() {
    let candidate = || {
        json!({
            "event": "local_candidate",
            "candidate_type": "host",
            "address": "192.0.2.7",
            "port": 49152,
            "protocol": "udp"
        })
    };
    let selected = |local_type: &str, remote_type: &str, remote_address: Value| {
        json!({
            "event": "selected_candidate_pair",
            "peer": "peer-id",
            "local_candidate_type": local_type,
            "remote_candidate_type": remote_type,
            "local_candidate_address": "192.0.2.7",
            "remote_candidate_address": remote_address
        })
    };
    let valid_local = vec![candidate(), selected("host", "host", json!("192.0.2.8"))];
    let valid_peer = vec![candidate()];
    assert!(validate_baseline_direct_path(&valid_local, &valid_peer, "peer-id").is_ok());

    let cases = [
        (
            "remote server-reflexive",
            vec![candidate(), selected("host", "srflx", json!("192.0.2.8"))],
            valid_peer.clone(),
        ),
        (
            "remote relay",
            vec![candidate(), selected("host", "relay", json!("192.0.2.8"))],
            valid_peer.clone(),
        ),
        (
            "local non-host",
            vec![candidate(), selected("srflx", "host", json!("192.0.2.8"))],
            valid_peer.clone(),
        ),
        ("peer advertised nothing", valid_local.clone(), Vec::new()),
        (
            "peer advertised relay",
            valid_local.clone(),
            vec![json!({
                "event": "local_candidate",
                "candidate_type": "relay",
                "address": "192.0.2.8",
                "port": 49153,
                "protocol": "udp"
            })],
        ),
        (
            "peer advertised non-UDP host",
            valid_local.clone(),
            vec![json!({
                "event": "local_candidate",
                "candidate_type": "host",
                "address": "192.0.2.8",
                "port": 49153,
                "protocol": "tcp"
            })],
        ),
        (
            "host omitted remote address",
            vec![candidate(), selected("host", "host", Value::Null)],
            valid_peer.clone(),
        ),
    ];
    for (name, local, peer) in cases {
        assert!(
            validate_baseline_direct_path(&local, &peer, "peer-id").is_err(),
            "{name} must fail closed"
        );
    }
}

/// Require the nominated direct path and every advertisement to use dialable IPv6.
/// A remote peer-reflexive candidate is legitimate when ICE learns its endpoint
/// before signaling registers the host candidate. Its actual address is required.
fn validate_ipv6_direct_path(events: &[Value], peer_id: &str) -> Result<(), String> {
    let selected = events_named(events, "selected_candidate_pair");
    if selected.len() != 1 {
        return Err(format!(
            "expected one nominated pair, got {}",
            selected.len()
        ));
    }
    let selected = selected[0];
    if selected.get("peer").and_then(Value::as_str) != Some(peer_id) {
        return Err("selected pair belongs to another peer".to_string());
    }
    if selected.get("local_candidate_type").and_then(Value::as_str) != Some("host")
        || !matches!(
            selected
                .get("remote_candidate_type")
                .and_then(Value::as_str),
            Some("host" | "prflx")
        )
    {
        return Err("selected IPv6 path must be host to host or peer-reflexive".to_string());
    }
    let require_ipv6 = |raw: Option<&str>, field: &str| -> Result<(), String> {
        let raw = raw.ok_or_else(|| format!("missing {field}"))?;
        let IpAddr::V6(address) = parse_concrete_unicast(raw, field)? else {
            return Err(format!("{field} is not IPv6"));
        };
        if address.is_unicast_link_local() {
            return Err(format!("{field} cannot carry a link-local scope"));
        }
        Ok(())
    };
    for field in ["local_candidate_address", "remote_candidate_address"] {
        require_ipv6(selected.get(field).and_then(Value::as_str), field)?;
    }
    let advertised = events_named(events, "local_candidate");
    if advertised.is_empty() {
        return Err("no advertised host candidates".to_string());
    }
    for candidate in advertised {
        if candidate.get("candidate_type").and_then(Value::as_str) != Some("host") {
            return Err("IPv6-only direct cell advertised a non-host candidate".to_string());
        }
        require_ipv6(
            candidate.get("address").and_then(Value::as_str),
            "advertised address",
        )?;
    }
    Ok(())
}

fn assert_ipv6_host_path(events: &[Value], who: &str, peer_id: &str, failure_context: &str) {
    validate_ipv6_direct_path(events, peer_id)
        .unwrap_or_else(|error| panic!("{who}: {error};\n{failure_context}"));
}

/// Issue #892: a nominated peer-reflexive IPv6 path has real address evidence.
#[test]
fn ipv6_direct_oracle_accepts_exact_peer_reflexive_address_evidence() {
    for remote_type in ["host", "prflx"] {
        let events = vec![
            json!({ "event": "local_candidate", "candidate_type": "host", "address": "::1" }),
            json!({
                "event": "selected_candidate_pair", "peer": "peer-id",
                "local_candidate_type": "host", "remote_candidate_type": remote_type,
                "local_candidate_address": "::1", "remote_candidate_address": "::1"
            }),
        ];
        assert_ipv6_host_path(&events, "fixture", "peer-id", "exact nominated IPv6 path");
    }
}

/// Issue #892: correct advertisements cannot substitute for selected-path evidence.
#[test]
fn ipv6_direct_oracle_rejects_incomplete_or_non_ipv6_evidence() {
    let valid = vec![
        json!({ "event": "local_candidate", "candidate_type": "host", "address": "::1" }),
        json!({
            "event": "selected_candidate_pair", "peer": "peer-id",
            "local_candidate_type": "host", "remote_candidate_type": "prflx",
            "local_candidate_address": "::1", "remote_candidate_address": "::1"
        }),
    ];
    for (event, field, value) in [
        (1, "remote_candidate_address", Value::Null),
        (1, "local_candidate_address", Value::Null),
        (1, "remote_candidate_address", json!("127.0.0.1")),
        (1, "local_candidate_address", json!("127.0.0.1")),
        (1, "remote_candidate_address", json!("::")),
        (1, "remote_candidate_address", json!("ff02::1")),
        (1, "remote_candidate_address", json!("fe80::1")),
        (1, "remote_candidate_type", json!("srflx")),
        (1, "remote_candidate_type", json!("relay")),
        (1, "local_candidate_type", json!("prflx")),
        (1, "peer", json!("another-peer")),
        (0, "candidate_type", json!("relay")),
        (0, "address", json!("127.0.0.1")),
    ] {
        let mut invalid = valid.clone();
        invalid[event][field] = value.clone();
        assert!(
            validate_ipv6_direct_path(&invalid, "peer-id").is_err(),
            "must reject {field}={value}"
        );
    }
    for missing_event in [0, 1] {
        let mut invalid = valid.clone();
        invalid.remove(missing_event);
        assert!(validate_ipv6_direct_path(&invalid, "peer-id").is_err());
    }
    let mut missing_address = valid.clone();
    missing_address[1]
        .as_object_mut()
        .unwrap()
        .remove("remote_candidate_address");
    assert!(validate_ipv6_direct_path(&missing_address, "peer-id").is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_peer_mesh_exchanges_over_live_webrtc() {
    let _serial = acquire_serial().await;
    let run = run_two_peer_mesh("interop-cross-platform-smoke", &[]).await;

    for (index, who) in TWO_CLIENT_NAMES.iter().enumerate() {
        let peer_id = run.ids[1 - index].as_str();
        let peers = BTreeSet::from([peer_id]);
        let window = run.window(index);
        let plan = session_plan(window, who, "mesh", 1);
        assert!(
            plan.get("host").is_some_and(Value::is_null),
            "{who}: mesh plans elect no host: {plan}"
        );

        assert_pair_connected_exactly(window, who, &peers);
        let failure_context = run.selected_pair_failure_context(index);
        assert_baseline_direct_path(
            window,
            run.window(1 - index),
            who,
            peer_id,
            &failure_context,
        );
        assert_exchange_sent_to(&run.logs[index], who, &peers);
        assert_exchange_received_from(&run.logs[index], who, &peers);
        assert_transport_status_true(&run.logs[index], who);
    }
}

/// #1240: qualify all negotiated-channel pairs in three-player service topologies.
#[tokio::test(flavor = "multi_thread")]
async fn godot_profile_three_player_mesh_and_host_exchange() {
    let _serial = acquire_serial().await;
    for profile in ["godot", "godot-stable"] {
        for topology in ["mesh", "host"] {
            let args = ["--channel-profile", profile];
            let configs = std::array::from_fn(|_| ClientConfig {
                extra_args: &args,
                ..ClientConfig::full()
            });
            let run = run_three_clients(topology, "interop-godot-three", &configs).await;
            let mut generation = None;
            for (index, who) in CLIENT_NAMES.iter().enumerate() {
                let peers = if topology == "mesh" || index == 0 {
                    run.other_ids(index)
                } else {
                    BTreeSet::from([run.ids[0].as_str()])
                };
                let window = run.window(index);
                let plan = session_plan(window, who, topology, peers.len());
                if let Some(expected) = generation {
                    assert_eq!(plan["generation"], expected);
                }
                generation = Some(plan["generation"].clone());
                let expected_plan: BTreeSet<_> = peers
                    .iter()
                    .map(|peer| {
                        (
                            (*peer).to_string(),
                            if topology == "mesh" {
                                run.ids[index].as_str() < *peer
                            } else {
                                index != 0
                            },
                        )
                    })
                    .collect();
                assert_eq!(
                    plan_peers(plan, who).into_iter().collect::<BTreeSet<_>>(),
                    expected_plan
                );
                if topology == "host" {
                    assert_eq!(plan["host"], run.ids[0]);
                } else {
                    assert!(plan["host"].is_null());
                }
                assert_pair_connected_exactly(window, who, &peers);
                let opened: BTreeSet<_> = events_named(window, "channel_open")
                    .iter()
                    .map(|event| (str_field(event, "peer"), str_field(event, "label")))
                    .collect();
                let expected_opened: BTreeSet<_> = peers
                    .iter()
                    .flat_map(|peer| {
                        ["reliable", "ordered", "unreliable"].map(|label| (*peer, label))
                    })
                    .collect();
                assert_eq!(opened, expected_opened);
                assert_eq!(events_named(window, "channel_open").len(), peers.len() * 3);
                assert_exchange_received_from(&run.logs[index], who, &peers);
                assert_exchange_sent_to(&run.logs[index], who, &peers);
                assert_transport_status_true(&run.logs[index], who);
                assert_live_relay_floor(&run, index);
            }
        }
    }
}

/// Qualify server-brokered sessions for the negotiated Godot channel profile.
#[tokio::test(flavor = "multi_thread")]
async fn godot_profile_completes_server_brokered_peer_exchange() {
    let _serial = acquire_serial().await;
    for profile in ["godot", "godot-stable"] {
        let run = run_two_peer_mesh("interop-godot-profile", &["--channel-profile", profile]).await;
        for (index, who) in TWO_CLIENT_NAMES.iter().enumerate() {
            let peer_id = run.ids[1 - index].as_str();
            let peers = BTreeSet::from([peer_id]);
            let window = run.window(index);
            session_plan(window, who, "mesh", 1);
            assert_pair_connected_exactly(window, who, &peers);
            let labels: BTreeSet<_> = window
                .iter()
                .filter(|event| event["event"] == "channel_open" && event["peer"] == peer_id)
                .map(|event| str_field(event, "label"))
                .collect();
            assert_eq!(
                labels,
                BTreeSet::from(["reliable", "ordered", "unreliable"]),
                "{who}: every negotiated channel must be open"
            );
            assert_exchange_sent_to(&run.logs[index], who, &peers);
            assert_exchange_received_from(&run.logs[index], who, &peers);
            assert_transport_status_true(&run.logs[index], who);
        }
    }
}

// Regression #889: retain connected channel observations when only exchange debt expires.
#[tokio::test(flavor = "multi_thread")]
async fn connected_peer_exchange_cutoff_keeps_live_channel_snapshot() {
    let _serial = acquire_serial().await;
    let mut server = spawn_server("mesh").await;
    let workdir = tempfile::tempdir().expect("create client workdir");
    let reliable = workdir.path().join("release-reliable");
    let unreliable = workdir.path().join("hold-unreliable");
    std::fs::write(&reliable, b"release").unwrap();
    let args = [
        "--exchange-release-file",
        reliable.to_str().unwrap(),
        "--unreliable-exchange-release-file",
        unreliable.to_str().unwrap(),
    ];
    let url = server.v3_ws_url();
    let mut cutoff = spawn_client_with_windows(
        &ClientSpec {
            name: "cutoff",
            server_url: &url,
            game_name: "interop-connected-exchange-cutoff",
            join_code: None,
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &args,
        },
        workdir.path(),
        8,
        30,
    );
    let created = cutoff.await_event("room_created", EVENT_TIMEOUT).await;
    let mut incumbent = spawn_client_with_windows(
        &ClientSpec {
            name: "incumbent",
            server_url: &url,
            game_name: "interop-connected-exchange-cutoff",
            join_code: Some(str_field(&created, "room_code")),
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &args,
        },
        workdir.path(),
        30,
        45,
    );
    cutoff
        .await_event("exchange_reliable_ready", EVENT_TIMEOUT)
        .await;
    incumbent
        .await_event("exchange_reliable_ready", EVENT_TIMEOUT)
        .await;
    let peer = player_id_of(&incumbent.events, &incumbent.name);
    assert_eq!(
        cutoff.drain_to_exit(Duration::from_secs(12)).await,
        1,
        "{}",
        cutoff.diagnostics()
    );
    incumbent.assert_running("the cutoff must precede remote departure");
    let stderr = cutoff.stderr_text();
    let records: Vec<_> = stderr
        .lines()
        .filter(|line| line.contains("Exchange timed out"))
        .collect();
    assert_eq!(records.len(), 1, "{stderr}");
    let (prefix, snapshot) = records[0]
        .split_once("snapshot=")
        .expect("exchange snapshot");
    assert!(prefix.contains(&peer), "{stderr}");
    let snapshot: Value = serde_json::from_str(snapshot).expect("snapshot JSON");
    assert_eq!(snapshot["missing_sent"], json!(["unreliable"]));
    assert_eq!(snapshot["missing_received"], json!(["unreliable"]));
    assert_eq!(snapshot["connected"], true);
    for label in ["reliable", "unreliable"] {
        assert_eq!(snapshot["link"]["channels"][label]["registered"], true);
        assert_eq!(snapshot["link"]["channels"][label]["open_observed"], true);
    }
    incumbent.terminate().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn departed_connected_peer_keeps_unreliable_exchange_debt() {
    let _serial = acquire_serial().await;
    let mut server = spawn_server("mesh").await;
    let workdir = tempfile::tempdir().expect("create client workdir");
    let exchange_release_file = workdir.path().join("release-reliable-exchange");
    let unreliable_release_file = workdir.path().join("hold-unreliable-exchange");
    std::fs::write(&exchange_release_file, b"release").expect("pre-release the reliable exchange");
    let exchange_release_path = exchange_release_file
        .to_str()
        .expect("temporary exchange-release path is UTF-8");
    let unreliable_release_path = unreliable_release_file
        .to_str()
        .expect("temporary unreliable-release path is UTF-8");
    let args = [
        "--exchange-release-file",
        exchange_release_path,
        "--unreliable-exchange-release-file",
        unreliable_release_path,
        "--p2p-timeout-secs",
        "5",
    ];
    let url = server.v3_ws_url();

    let mut survivor = spawn_client_with_windows(
        &ClientSpec {
            name: TWO_CLIENT_NAMES[0],
            server_url: &url,
            game_name: "interop-departed-exchange-debt",
            join_code: None,
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &args,
        },
        workdir.path(),
        15,
        30,
    );
    let created = survivor.await_event("room_created", EVENT_TIMEOUT).await;
    let room_code = str_field(&created, "room_code").to_string();
    let mut departing = spawn_client_with_windows(
        &ClientSpec {
            name: TWO_CLIENT_NAMES[1],
            server_url: &url,
            game_name: "interop-departed-exchange-debt",
            join_code: Some(&room_code),
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &args,
        },
        workdir.path(),
        15,
        30,
    );

    survivor
        .await_event("exchange_reliable_ready", CLIENT_EXIT_TIMEOUT)
        .await;
    departing
        .await_event("exchange_reliable_ready", CLIENT_EXIT_TIMEOUT)
        .await;
    let departed_id = player_id_of(&departing.events, &departing.name);
    departing.terminate().await;
    survivor.await_event("player_left", EVENT_TIMEOUT).await;

    let exit_code = survivor.drain_to_exit(Duration::from_secs(15)).await;
    assert_eq!(
        exit_code,
        1,
        "the survivor must fail closed when a connected peer departs before unreliable exchange;\n{}",
        survivor.diagnostics()
    );
    let error = single_event(&survivor.events, "error", &survivor.name);
    let message = str_field(error, "message");
    assert!(
        message.contains("exchange incomplete") && message.contains(&departed_id),
        "the failure must retain the departed peer's exchange debt, got {message:?};\n{}",
        survivor.diagnostics()
    );
    let exiting = single_event(&survivor.events, "exiting", &survivor.name);
    assert_eq!(exiting.get("code").and_then(Value::as_i64), Some(1));
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ipv6_only_mesh_pair_exchanges_on_a_host_ipv6_path() {
    let _serial = acquire_serial().await;
    require_ipv6_ice_interface();
    let run = run_two_peer_mesh("interop-ipv6", &IPV6_ARGS).await;

    for (index, who) in TWO_CLIENT_NAMES.iter().enumerate() {
        let peer_id = run.ids[1 - index].as_str();
        let peers = BTreeSet::from([peer_id]);
        let window = run.window(index);

        // A live WebRTC pair carried the session, not the relay floor.
        assert_pair_connected_exactly(window, who, &peers);
        assert_transport_status_true(&run.logs[index], who);
        // Bound the fallback claim to the LIVE session. A sibling that exits
        // first legitimately drives this client's status to `false` plus one
        // `fallback_engaged` — and the server emits that transition BEFORE
        // `PlayerLeft`, so `scenario_window` does not exclude it (reproduced
        // 4 times in 12 single-core runs). What must hold is that the relay
        // floor never carried the exchange.
        let live_end = run.logs[index]
            .iter()
            .rposition(|event| {
                event.get("event").and_then(Value::as_str) == Some("channel_message")
            })
            .unwrap_or_else(|| {
                panic!(
                    "{who}: the exchange produced no channel messages;\n{}",
                    run.diagnostics(index)
                )
            })
            + 1;
        assert!(
            events_named(&run.logs[index][..live_end], "fallback_engaged").is_empty(),
            "{who}: the IPv6 host path must carry the exchange, not the relay fallback;\n{}",
            run.diagnostics(index)
        );
        // Teardown produces at most one such transition, so this still catches
        // a path that collapses right after the exchange (or flaps) without
        // re-introducing the race the bound above avoids.
        assert!(
            events_named(&run.logs[index], "fallback_engaged").len() <= 1,
            "{who}: at most one fallback transition (the sibling's departure) may ever occur;\n{}",
            run.diagnostics(index)
        );

        // ...over IPv6, with the exact exchange on both channel labels.
        let failure_context = run.selected_pair_failure_context(index);
        assert_ipv6_host_path(window, who, peer_id, &failure_context);
        assert_exchange_sent_to(&run.logs[index], who, &peers);
        assert_exchange_received_from(&run.logs[index], who, &peers);
    }
}

/// Unsupported opaque requests remain viable JSON relay sessions on the
/// default server. Both clients must consume the notice before the
/// Authenticated acknowledgement.
#[tokio::test(flavor = "multi_thread")]
async fn unsupported_opaque_requests_downgrade_to_json_and_relay_between_reference_clients() {
    let _serial = acquire_serial().await;
    for requested in ["rkyv", "protobuf"] {
        let mut server = spawn_server("relay").await;
        let workdir = tempfile::tempdir().expect("downgrade client workdir");
        let url = server.v3_ws_url();
        let release_file = workdir.path().join("release-successful-clients");
        let release_path = release_file.to_str().expect("release path UTF-8");
        let args = [
            "--supported-topologies",
            "relay",
            "--supported-transports",
            "relay",
            "--game-data-format",
            requested,
            "--success-release-file",
            release_path,
        ];
        let payloads = [
            format!("{requested}: créateur 🐟"),
            format!("{requested}: 加入者 🐠"),
        ];
        let game_name = format!("interop-downgrade-{requested}");
        let mut creator = spawn_client(
            &ClientSpec {
                name: TWO_CLIENT_NAMES[0],
                server_url: &url,
                game_name: &game_name,
                join_code: None,
                peers: 2,
                exchange: false,
                relay_payload: Some(&payloads[0]),
                extra_args: &args,
            },
            workdir.path(),
        );
        let created = creator.await_event("room_created", EVENT_TIMEOUT).await;
        let room_code = str_field(&created, "room_code").to_string();
        let mut joiner = spawn_client(
            &ClientSpec {
                name: TWO_CLIENT_NAMES[1],
                server_url: &url,
                game_name: &game_name,
                join_code: Some(&room_code),
                peers: 2,
                exchange: false,
                relay_payload: Some(&payloads[1]),
                extra_args: &args,
            },
            workdir.path(),
        );
        joiner
            .await_event("success_criteria_met", CLIENT_EXIT_TIMEOUT)
            .await;
        creator
            .await_event("success_criteria_met", CLIENT_EXIT_TIMEOUT)
            .await;
        let mut clients = [creator, joiner];
        for client in &mut clients {
            client.assert_running("at the shared downgrade success barrier");
        }
        std::fs::write(&release_file, b"release").expect("release both downgraded clients");
        for client in &mut clients {
            drain_expect_success(client).await;
        }

        for (index, who) in TWO_CLIENT_NAMES.iter().enumerate() {
            let log = &clients[index].events;
            let diagnostic = clients[index].diagnostics();
            let notice = single_event(log, "error", who);
            let message = str_field(notice, "message");
            assert!(message.contains(&format!("'{requested}'"))
                && message.contains("downgraded the session to JSON"),
                "{who}/{requested}: exactly one expected nonfatal downgrade notice: {notice};\n{diagnostic}");
            let position = |name| {
                log.iter()
                    .position(|event| event["event"] == name)
                    .unwrap_or_else(|| panic!("{who}/{requested}: missing {name};\n{diagnostic}"))
            };
            assert!(position("error") < position("authenticated")
                && position("authenticated") < position("protocol_info")
                && position("protocol_info") < position("room_joined"),
                "{who}/{requested}: downgrade must precede Authenticated and room entry;\n{diagnostic}");
            single_event(log, "authenticated", who);
            assert_eq!(
                single_event(log, "protocol_info", who)["negotiated_version"],
                3
            );
            single_event(log, "success_criteria_met", who);
            single_event(log, "game_starting", who);
            relay_session_plan(log, who);
            let sender_id = player_id_of(&clients[1 - index].events, TWO_CLIENT_NAMES[1 - index]);
            let expected = BTreeMap::from([(sender_id.as_str(), payloads[1 - index].as_str())]);
            assert_relay_floor_traffic(log, who, &expected);
            let received = single_event(log, "game_data_received", who);
            assert_eq!(
                received["payload"],
                json!({"relay_msg":payloads[1-index]}),
                "{who}/{requested}: exact JSON payload proves JSON adoption;\n{diagnostic}"
            );
            assert!(
                received["seq"].as_u64().is_some_and(|seq| seq > 0)
                    && received["epoch"].as_u64().is_some_and(|epoch| epoch > 0),
                "{who}/{requested}: positive v3 delivery stamps: {received}"
            );
            for report in events_named(log, "delivery_report") {
                let payload: signal_fish_server::protocol::DeliveryReportPayload =
                    serde_json::from_value(report["report"].clone())
                        .expect("delivery report payload");
                assert!(
                    payload.gaps.is_empty(),
                    "{who}/{requested}: JSON relay must not report omitted deliveries: {report}"
                );
            }
            for tag in [
                "new_peer",
                "signal_sent",
                "signal_received",
                "p2p_pair_connected",
                "pc_state",
                "local_candidate",
                "channel_open",
                "channel_message",
                "channel_message_sent",
                "transport_status_sent",
                "peer_transport_status",
                "fallback_engaged",
            ] {
                assert!(
                    events_named(log, tag).is_empty(),
                    "{who}/{requested}: relay-only session must not emit {tag};\n{diagnostic}"
                );
            }
        }
        server.shutdown().await;
    }
}

/// Issue #627, client half: with the server's `protocol.enable_rkyv_game_data`
/// opt-in on, two reference clients negotiate `rkyv` in `Authenticate`, each
/// `--relay-payload` leaves as one raw binary frame, and each arrives at the
/// peer in the strict v3 envelope — surfaced as a `game_data_received` event
/// carrying the encoding token plus the base64 payload (lossless; the client
/// never guesses at the opaque bytes). The relay floor carries the whole
/// proof (relay-only advertisements, no WebRTC), and both processes meet the
/// standard success criteria, so an opaque receipt satisfies every gate a
/// JSON receipt does.
#[tokio::test(flavor = "multi_thread")]
async fn opaque_rkyv_negotiation_relays_end_to_end_between_reference_clients() {
    let _serial = acquire_serial().await;
    let server = spawn_server_with_extra_env(
        "relay",
        &[(
            "SIGNAL_FISH__PROTOCOL__ENABLE_RKYV_GAME_DATA",
            "true".to_string(),
        )],
    )
    .await;
    let workdir = tempfile::tempdir().expect("create client workdir");
    let url = server.v3_ws_url();
    let success_release_file = workdir.path().join("release-successful-clients");
    let success_release_path = success_release_file
        .to_str()
        .expect("temporary success-release path is UTF-8");
    let encoding_args: [&str; 6] = [
        "--supported-topologies",
        "relay",
        "--supported-transports",
        "relay",
        "--game-data-format",
        "rkyv",
    ];
    let client_args: Vec<&str> = encoding_args
        .iter()
        .copied()
        .chain(["--success-release-file", success_release_path])
        .collect();

    let mut creator = spawn_client(
        &ClientSpec {
            name: TWO_CLIENT_NAMES[0],
            server_url: &url,
            game_name: "interop-opaque-rkyv",
            join_code: None,
            peers: 2,
            exchange: false,
            relay_payload: Some(&relay_payload_for(TWO_CLIENT_NAMES[0])),
            extra_args: &client_args,
        },
        workdir.path(),
    );
    let created = creator.await_event("room_created", EVENT_TIMEOUT).await;
    let room_code = str_field(&created, "room_code").to_string();
    let mut joiner = spawn_client(
        &ClientSpec {
            name: TWO_CLIENT_NAMES[1],
            server_url: &url,
            game_name: "interop-opaque-rkyv",
            join_code: Some(&room_code),
            peers: 2,
            exchange: false,
            relay_payload: Some(&relay_payload_for(TWO_CLIENT_NAMES[1])),
            extra_args: &client_args,
        },
        workdir.path(),
    );

    // Independent success on both sides: the negotiated-rkyv receipt path
    // must feed the relay-receipt criterion exactly as the JSON path does.
    joiner
        .await_event("success_criteria_met", CLIENT_EXIT_TIMEOUT)
        .await;
    creator
        .await_event("success_criteria_met", CLIENT_EXIT_TIMEOUT)
        .await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    let mut clients = vec![creator, joiner];
    for client in &mut clients {
        client.assert_running("while held at the shared success barrier");
    }
    std::fs::write(&success_release_file, b"release").expect("release successful clients together");

    for client in &mut clients {
        drain_expect_success(client).await;
    }

    for (index, who) in TWO_CLIENT_NAMES.iter().enumerate() {
        let log = &clients[index].events;
        let sender = TWO_CLIENT_NAMES[1 - index];
        // The sender's id lives in the SENDER's own `room_joined` event.
        let sender_id = player_id_of(&clients[1 - index].events, sender);
        let expected_payload = BASE64_STANDARD.encode(relay_payload_for(sender));

        let received = events_named(log, "game_data_received");
        assert_eq!(
            received.len(),
            1,
            "{who}: exactly one opaque relay payload expected;\n{}",
            clients[index].diagnostics()
        );
        let event = &received[0];
        assert_eq!(
            event.get("from").and_then(Value::as_str),
            Some(sender_id.as_str()),
            "{who}: opaque payload must carry the sender attribution: {event}"
        );
        let payload = event
            .get("payload")
            .expect("game_data_received carries a payload object");
        assert_eq!(
            payload.get("encoding").and_then(Value::as_str),
            Some("rkyv"),
            "{who}: the event must name the negotiated encoding: {event}"
        );
        assert_eq!(
            payload.get("payload").and_then(Value::as_str),
            Some(expected_payload.as_str()),
            "{who}: the relayed opaque bytes must round-trip losslessly: {event}"
        );
        assert!(
            event.get("seq").and_then(Value::as_u64).is_some()
                && event.get("epoch").and_then(Value::as_u64).is_some(),
            "{who}: the v3 delivery stamps must survive the opaque relay: {event}"
        );

        // No accountability noise: an opaque session produces no
        // unsupported-format advisory and no error event of any kind.
        assert!(
            events_named(log, "error").is_empty(),
            "{who}: opaque relay must produce no error events;\n{}",
            clients[index].diagnostics()
        );
    }
    tokio::time::timeout(
        Duration::from_secs(UNSUPPORTED_FORMAT_WAVE_SECS),
        unsupported_format_advisory_wave(&url, workdir.path()),
    )
    .await
    .expect("all native/raw-peer operations share the 30-second follow-up deadline");
}

/// A raw opaque peer provides controlled mixed-format traffic; the production
/// native process must validate it and complete its ordinary relay criteria.
async fn unsupported_format_advisory_wave(url: &str, workdir: &std::path::Path) {
    use signal_fish_reference_native::wire;
    use signal_fish_server::protocol::{
        ClientMessage, DeliveryCountersByClass, DeliveryGap, DeliveryGapReason,
        DeliveryReportPayload, GameDataEncoding, ServerMessage, Topology, Transport,
    };
    let window = Duration::from_secs(UNSUPPORTED_FORMAT_WAVE_SECS);
    let release = workdir.join("release-unsupported-format-observer");
    let release_path = release.to_str().expect("release path UTF-8");
    let native_payload = "native JSON retour 🐟";
    let continuation = json!({"relay_msg": "after opaque omission: 続行 🐠"});
    let mut native = spawn_client_with_windows(
        &ClientSpec {
            name: "json-observer",
            server_url: url,
            game_name: "interop-unsupported-rkyv",
            join_code: None,
            peers: 2,
            exchange: false,
            relay_payload: Some(native_payload),
            extra_args: &[
                "--supported-topologies",
                "relay",
                "--supported-transports",
                "relay",
                "--success-release-file",
                release_path,
            ],
        },
        workdir,
        UNSUPPORTED_FORMAT_WAVE_SECS,
        UNSUPPORTED_FORMAT_WAVE_SECS,
    );
    let created = native.await_event("room_created", window).await;
    let room_code = str_field(&created, "room_code").to_string();
    let mut peer = wire::connect(url)
        .await
        .expect("connect opted-in opaque peer");
    wire::send_client_message(
        &mut peer,
        &ClientMessage::Authenticate {
            app_id: harness::INTEROP_APP_ID.to_string(),
            connect_token: None,
            sdk_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            platform: Some("interop-test".to_string()),
            game_data_format: Some(GameDataEncoding::Rkyv),
            protocol_version: Some(3),
            supported_transports: Some(vec![Transport::Relay]),
            supported_topologies: Some(vec![Topology::Relay]),
            requested_capabilities: None,
            game_data_codecs: None,
        },
    )
    .await
    .expect("authenticate opaque peer");
    assert!(matches!(
        wire::next_server_message(&mut peer, window)
            .await
            .expect("authenticated"),
        ServerMessage::Authenticated { .. }
    ));
    let ServerMessage::ProtocolInfo(info) = wire::next_server_message(&mut peer, window)
        .await
        .expect("protocol info")
    else {
        panic!("opaque peer must receive ProtocolInfo after Authenticated")
    };
    assert_eq!(info.protocol_version, Some(3));
    assert!(info.game_data_formats.contains(&GameDataEncoding::Rkyv));
    wire::send_client_message(
        &mut peer,
        &ClientMessage::JoinRoom {
            game_name: "interop-unsupported-rkyv".to_string(),
            room_code: Some(room_code),
            player_name: "opaque-rkyv-peer".to_string(),
            max_players: Some(2),
            supports_authority: Some(false),
            relay_transport: None,
            password: None,
            join_only: Some(true),
        },
    )
    .await
    .expect("join observer's room");
    let sender = loop {
        match wire::next_server_message(&mut peer, window)
            .await
            .expect("join response")
        {
            ServerMessage::RoomJoined(room) => break room.player_id,
            ServerMessage::DeliveryReport(report) => assert!(report.gaps.is_empty()),
            ServerMessage::RelayStats { .. } => {}
            other => panic!("unexpected opaque join preface: {other:?}"),
        }
    };
    wire::send_client_message(&mut peer, &ClientMessage::PlayerReady)
        .await
        .expect("ready opaque peer");
    let mut started = false;
    let mut planned = false;
    let mut native_return = None;
    while !(started && planned) {
        match wire::next_server_message(&mut peer, window)
            .await
            .expect("finalize room")
        {
            ServerMessage::GameStarting { .. } => started = true,
            ServerMessage::SessionPlan(plan) => {
                assert_eq!(plan.topology, Topology::Relay);
                assert_eq!(plan.transport, Transport::Relay);
                assert!(plan.peers.is_empty());
                planned = true;
            }
            message @ ServerMessage::GameData { .. } => {
                assert!(
                    native_return.replace(message).is_none(),
                    "only one native return payload"
                );
            }
            ServerMessage::DeliveryReport(report) => assert!(report.gaps.is_empty()),
            ServerMessage::LobbyStateChanged { .. }
            | ServerMessage::RelayStats { .. }
            | ServerMessage::PlayerJoined { .. } => {}
            other => panic!("unexpected opaque finalization message: {other:?}"),
        }
    }
    // Binary seq1 is deliberately unrepresentable at the JSON recipient.
    // Text remains the universal control/JSON carrier after opaque negotiation.
    wire::send_game_data_binary(&mut peer, vec![0xff, 0, 0x80, b'{', b'}'])
        .await
        .expect("opaque omission");
    wire::send_game_data(&mut peer, continuation.clone())
        .await
        .expect("JSON continuation");
    native.await_event("success_criteria_met", window).await;
    native.assert_running("after validating the unsupported report and JSON continuation");
    let native_id = player_id_of(&native.events, "json-observer");
    loop {
        let message = match native_return.take() {
            Some(message) => message,
            None => wire::next_server_message(&mut peer, window)
                .await
                .expect("native return payload"),
        };
        match message {
            ServerMessage::GameData {
                from_player,
                data,
                seq,
                epoch,
                class,
                key,
                ..
            } => {
                assert_eq!(from_player.to_string(), native_id);
                assert_eq!(data, json!({"relay_msg": native_payload}));
                assert_eq!((seq, epoch, class, key), (Some(1), Some(1), None, None));
                break;
            }
            ServerMessage::DeliveryReport(report) => assert!(report.gaps.is_empty()),
            ServerMessage::LobbyStateChanged { .. }
            | ServerMessage::RelayStats { .. }
            | ServerMessage::PlayerJoined { .. } => {}
            other => panic!("unexpected JSON return message: {other:?}"),
        }
    }
    std::fs::write(release, b"release").expect("release validated JSON observer");
    drain_expect_success(&mut native).await;
    let log = &native.events;
    single_event(log, "authenticated", "json-observer");
    assert_eq!(
        single_event(log, "protocol_info", "json-observer")["negotiated_version"],
        3
    );
    single_event(log, "game_starting", "json-observer");
    single_event(log, "success_criteria_met", "json-observer");
    relay_session_plan(log, "json-observer");
    let sender_name = sender.to_string();
    let expected = BTreeMap::from([(
        sender_name.as_str(),
        continuation["relay_msg"].as_str().expect("text"),
    )]);
    assert_relay_floor_traffic(log, "json-observer", &expected);
    let received = single_event(log, "game_data_received", "json-observer");
    assert_eq!(
        received["payload"], continuation,
        "only exact JSON continuation reaches the native application"
    );
    assert_eq!(
        (received["seq"].as_u64(), received["epoch"].as_u64()),
        (Some(2), Some(1))
    );
    let expected_gap = DeliveryGap {
        from_player: sender,
        epoch: 1,
        from_seq: 1,
        to_seq: 1,
        reason: DeliveryGapReason::UnsupportedFormat,
    };
    let mut gap_indices = Vec::new();
    let mut unsupported = 0;
    for (index, event) in log
        .iter()
        .enumerate()
        .filter(|(_, event)| event["event"] == "delivery_report")
    {
        let report: DeliveryReportPayload =
            serde_json::from_value(event["report"].clone()).expect("typed report");
        let counters = report.per_class;
        assert_eq!(counters.latest, DeliveryCountersByClass::default().latest);
        assert_eq!(
            counters.volatile,
            DeliveryCountersByClass::default().volatile
        );
        assert_eq!(counters.reliable.abandoned, 0);
        assert!(counters.reliable.delivered <= 1);
        assert!(
            counters.reliable.unsupported_format >= unsupported
                && counters.reliable.unsupported_format <= 1
        );
        assert_eq!(
            counters.reliable.unsupported_format - unsupported,
            u64::try_from(report.gaps.len()).expect("single-sequence gap count"),
            "every unsupported counter increment has its exact new range",
        );
        unsupported = counters.reliable.unsupported_format;
        for gap in report.gaps {
            assert_eq!(
                gap, expected_gap,
                "no unrelated, duplicate, or widened omission"
            );
            gap_indices.push(index);
        }
    }
    assert_eq!(unsupported, 1);
    assert_eq!(gap_indices.len(), 1);
    let notice = single_event(log, "error", "json-observer");
    let message = str_field(notice, "message");
    for required in [
        "UnsupportedGameDataFormat",
        "rkyv payload",
        &sender.to_string(),
    ] {
        assert!(
            message.contains(required),
            "exact nonfatal unsupported-format advisory: {message}"
        );
    }
    let notice_index = log
        .iter()
        .position(|event| event["event"] == "error")
        .expect("notice index");
    let received_index = log
        .iter()
        .position(|event| event["event"] == "game_data_received")
        .expect("receipt index");
    assert!(
        gap_indices[0] < notice_index && notice_index < received_index,
        "exact report precedes advisory and resumed delivery"
    );
    for tag in [
        "new_peer",
        "signal_sent",
        "signal_received",
        "channel_open",
        "channel_message",
        "p2p_pair_connected",
        "fallback_engaged",
    ] {
        assert!(
            events_named(log, tag).is_empty(),
            "relay-only observer must not emit {tag}"
        );
    }
    assert!(!native
        .diagnostics()
        .contains("delivery accountability violation"));
}

/// A real socket disconnect must restore the authoritative relay baseline,
/// consume the old room token, and retain the rotated token for a second restore.
#[tokio::test]
async fn repeated_room_restore_rebaselines_missed_game_data_and_rotates_tokens() {
    use signal_fish_reference_native::wire;
    use signal_fish_server::protocol::{
        ClientMessage, GameDataEncoding, ServerMessage, Topology, Transport,
    };
    let _serial = acquire_serial().await;
    let mut server = spawn_server("relay").await;
    let url = server.v3_ws_url();
    let workdir = tempfile::tempdir().expect("restore scenario workdir");
    let release = [
        workdir.path().join("disconnect-1"),
        workdir.path().join("disconnect-2"),
    ];
    let resume = [
        workdir.path().join("resume-1"),
        workdir.path().join("resume-2"),
    ];
    let success = workdir.path().join("success");
    let mut native = spawn_client_with_windows(
        &ClientSpec {
            name: "restoring",
            server_url: &url,
            game_name: "interop-repeated-restore",
            join_code: None,
            peers: 2,
            exchange: false,
            relay_payload: None,
            extra_args: &[
                "--supported-topologies",
                "relay",
                "--supported-transports",
                "relay",
                "--reconnect-release-file",
                release[0].to_str().unwrap(),
                "--reconnect-release-file",
                release[1].to_str().unwrap(),
                "--reconnect-resume-file",
                resume[0].to_str().unwrap(),
                "--reconnect-resume-file",
                resume[1].to_str().unwrap(),
                "--success-release-file",
                success.to_str().unwrap(),
            ],
        },
        workdir.path(),
        30,
        45,
    );
    let room = native.await_event("room_created", EVENT_TIMEOUT).await;
    native.await_event("room_joined", EVENT_TIMEOUT).await;
    let native_id = player_id_of(&native.events, "restoring");
    let mut peer = wire::connect(&url).await.expect("connect incumbent");
    wire::send_client_message(
        &mut peer,
        &ClientMessage::Authenticate {
            app_id: harness::INTEROP_APP_ID.to_string(),
            connect_token: None,
            sdk_version: None,
            platform: Some("interop-test".to_string()),
            game_data_format: Some(GameDataEncoding::Json),
            protocol_version: Some(3),
            supported_transports: Some(vec![Transport::Relay]),
            supported_topologies: Some(vec![Topology::Relay]),
            requested_capabilities: None,
            game_data_codecs: None,
        },
    )
    .await
    .expect("authenticate incumbent");
    await_restore_peer_message(&mut peer, |message| {
        matches!(message, ServerMessage::ProtocolInfo(_))
    })
    .await;
    wire::send_client_message(
        &mut peer,
        &ClientMessage::JoinRoom {
            game_name: "interop-repeated-restore".to_string(),
            room_code: Some(str_field(&room, "room_code").to_string()),
            player_name: "incumbent".to_string(),
            max_players: Some(2),
            supports_authority: Some(false),
            relay_transport: None,
            password: None,
            join_only: Some(true),
        },
    )
    .await
    .expect("join incumbent");
    let ServerMessage::RoomJoined(joined) = await_restore_peer_message(&mut peer, |message| {
        matches!(message, ServerMessage::RoomJoined(_))
    })
    .await
    else {
        unreachable!()
    };
    let peer_id = joined.player_id;
    wire::send_client_message(&mut peer, &ClientMessage::PlayerReady)
        .await
        .expect("ready incumbent");
    native.await_event("game_starting", EVENT_TIMEOUT).await;
    for attempt in 1..=2_usize {
        std::fs::write(&release[attempt - 1], b"release").unwrap();
        let started = native.await_event("reconnect_started", EVENT_TIMEOUT).await;
        assert_eq!(started["attempt"], attempt);
        assert!(
            events_named(&native.events, "success_criteria_met").is_empty(),
            "success must wait for every requested restore; {}",
            native.diagnostics()
        );
        await_restore_peer_message(&mut peer, |message| {
            matches!(message,
            ServerMessage::PlayerLeft { player_id, .. } if player_id.to_string() == native_id)
        })
        .await;
        // The recipient is demonstrably absent. A Pong fences processing of
        // this missed packet before the restore is released.
        wire::send_game_data(&mut peer, json!({"missed": attempt}))
            .await
            .expect("send missed traffic");
        wire::send_client_message(&mut peer, &ClientMessage::Ping)
            .await
            .expect("fence missed traffic");
        await_restore_peer_message(&mut peer, |message| matches!(message, ServerMessage::Pong))
            .await;
        native.assert_running("while restore is held");
        std::fs::write(&resume[attempt - 1], b"resume").unwrap();
        let restored = native.await_event("reconnected", EVENT_TIMEOUT).await;
        assert_eq!(restored["attempt"], attempt);
        assert_eq!(restored["player_id"], native_id);
        assert_eq!(restored["lobby_state"], "finalized");
        assert_eq!(restored["token_rotated"], true);
        let roster = restored["current_players"]
            .as_array()
            .expect("snapshot roster");
        assert_eq!(roster.len(), 2);
        assert!(roster.contains(&json!(native_id)));
        assert!(roster.contains(&json!(peer_id)));
        let watermarks = restored["sender_watermarks"]
            .as_array()
            .expect("snapshot watermarks");
        let watermark = watermarks
            .iter()
            .find(|mark| mark["player_id"] == peer_id.to_string())
            .expect("incumbent baseline");
        assert_eq!(watermark["epoch"], 1);
        assert_eq!(watermark["seq"], 2 * attempt - 1);
        assert!(
            !restored["replay"].is_null(),
            "v3 replay contract is mandatory"
        );
        // The first live packet follows the missed baseline exactly. Successful
        // receipt proves the client installed it rather than merely logging it.
        wire::send_game_data(&mut peer, json!({"live": attempt}))
            .await
            .expect("send resumed traffic");
        let live = native
            .await_event("game_data_received", EVENT_TIMEOUT)
            .await;
        assert_eq!(live["from"], peer_id.to_string());
        assert_eq!(live["payload"], json!({"live": attempt}));
        assert_eq!(live["seq"], 2 * attempt);
        assert_eq!(live["epoch"], 1);
        assert_eq!(
            events_named(&native.events, "session_plan").len(),
            attempt + 1,
            "each restore receives a fresh authoritative plan; {}",
            native.diagnostics()
        );
    }
    std::fs::write(success, b"success").unwrap();
    drain_expect_success(&mut native).await;
    assert_eq!(events_named(&native.events, "reconnected").len(), 2);
    assert_eq!(
        events_named(&native.events, "game_starting").len(),
        1,
        "restoring a finalized room must not restart the game"
    );
    assert_eq!(
        events_named(&native.events, "game_data_received").len(),
        2,
        "missed game data is never replayed"
    );
    assert!(
        events_named(&native.events, "error").is_empty(),
        "{}",
        native.diagnostics()
    );
    server.shutdown().await;
}

/// All ignored lifecycle frames share one absolute wait budget.
async fn await_restore_peer_message(
    peer: &mut signal_fish_reference_native::wire::WsStream,
    matches: impl Fn(&signal_fish_server::protocol::ServerMessage) -> bool,
) -> signal_fish_server::protocol::ServerMessage {
    use signal_fish_reference_native::wire;
    use signal_fish_server::protocol::ServerMessage;
    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            let message = wire::next_server_message(peer, EVENT_TIMEOUT)
                .await
                .expect("restore incumbent message");
            assert!(
                !matches!(
                    message,
                    ServerMessage::Error { .. } | ServerMessage::ReconnectionFailed { .. }
                ),
                "incumbent failure: {message:?}"
            );
            if matches(&message) {
                return message;
            }
        }
    })
    .await
    .expect("incumbent restore boundary within deadline")
}

/// A restored active room must build fresh WebRTC channels before sending
/// repeating reliable exchange and releasing the withheld unreliable half.
#[tokio::test]
async fn active_room_restore_rebuilds_live_webrtc_before_exact_exchange() {
    let _serial = acquire_serial().await;
    qualify_active_room_restore("reference", "mesh", 2).await;
}

/// #1240: retain negotiated Godot channels through host loss, election and restore.
#[tokio::test]
async fn godot_profile_restores_live_service_after_host_election() {
    let _serial = acquire_serial().await;
    for profile in ["godot", "godot-stable"] {
        qualify_active_room_restore(profile, "host", 3).await;
    }
}

async fn qualify_active_room_restore(profile: &str, topology: &str, channels: usize) {
    let mut server = spawn_server(topology).await;
    let url = server.v3_ws_url();
    let workdir = tempfile::tempdir().expect("WebRTC restore workdir");
    let disconnect = workdir.path().join("disconnect");
    let resume = workdir.path().join("resume");
    let exchange = workdir.path().join("restoring-exchange");
    let incumbent_exchange = workdir.path().join("incumbent-exchange");
    let unreliable = workdir.path().join("unreliable");
    let success = workdir.path().join("success");
    let common = [
        "--channel-profile",
        profile,
        "--exchange-release-file",
        incumbent_exchange.to_str().unwrap(),
        "--unreliable-exchange-release-file",
        unreliable.to_str().unwrap(),
        "--success-release-file",
        success.to_str().unwrap(),
    ];
    let mut restoring = spawn_client(
        &ClientSpec {
            name: "restoring-p2p",
            server_url: &url,
            game_name: "interop-p2p-room-restore",
            join_code: None,
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &[
                "--channel-profile",
                profile,
                "--exchange-release-file",
                exchange.to_str().unwrap(),
                "--unreliable-exchange-release-file",
                unreliable.to_str().unwrap(),
                "--success-release-file",
                success.to_str().unwrap(),
                "--reconnect-release-file",
                disconnect.to_str().unwrap(),
                "--reconnect-resume-file",
                resume.to_str().unwrap(),
            ],
        },
        workdir.path(),
    );
    let room = restoring.await_event("room_created", EVENT_TIMEOUT).await;
    let code = str_field(&room, "room_code");
    let mut incumbent = spawn_client(
        &ClientSpec {
            name: "incumbent-p2p",
            server_url: &url,
            game_name: "interop-p2p-room-restore",
            join_code: Some(code),
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &common,
        },
        workdir.path(),
    );
    for client in [&mut restoring, &mut incumbent] {
        client.await_event("exchange_ready", EVENT_TIMEOUT).await;
        assert_eq!(
            events_named(&client.events, "channel_open").len(),
            channels,
            "{}",
            client.diagnostics()
        );
        assert!(events_named(&client.events, "channel_message_sent").is_empty());
    }
    let ids = [
        player_id_of(&restoring.events, "restoring-p2p"),
        player_id_of(&incumbent.events, "incumbent-p2p"),
    ];
    if topology == "host" {
        for (index, client) in [&restoring, &incumbent].into_iter().enumerate() {
            let plan = session_plan(&client.events, &client.name, "host", 1);
            assert_eq!(plan["host"], ids[0], "the creator hosts before departure");
            assert_eq!(
                plan_peers(plan, &client.name),
                vec![(ids[1 - index].clone(), index == 1)]
            );
        }
    }
    std::fs::write(&exchange, b"exchange").unwrap();
    std::fs::write(&incumbent_exchange, b"exchange").unwrap();
    for client in [&mut restoring, &mut incumbent] {
        client
            .await_event("exchange_reliable_ready", EVENT_TIMEOUT)
            .await;
        assert_eq!(events_named(&client.events, "channel_message").len(), 1);
        assert_eq!(
            events_named(&client.events, "channel_message_sent").len(),
            1
        );
    }
    std::fs::remove_file(&exchange).unwrap();
    let initial_log_lengths = [restoring.events.len(), incumbent.events.len()];
    std::fs::write(disconnect, b"disconnect").unwrap();
    restoring
        .await_event("reconnect_started", EVENT_TIMEOUT)
        .await;
    incumbent.await_event("player_left", EVENT_TIMEOUT).await;
    let plan_count = events_named(&incumbent.events, "session_plan").len();
    std::fs::write(resume, b"resume").unwrap();
    let restored = restoring.await_event("reconnected", EVENT_TIMEOUT).await;
    assert_eq!(restored["player_id"], ids[0]);
    assert_eq!(restored["token_rotated"], true);
    restoring.await_event("exchange_ready", EVENT_TIMEOUT).await;
    // The incumbent keeps its logical exchange gate, so wait directly for
    // newly opened required channels rather than requiring a repeated ready event.
    tokio::time::timeout(EVENT_TIMEOUT, async {
        while events_named(&incumbent.events, "channel_open").len() < 2 * channels {
            incumbent.await_event("channel_open", EVENT_TIMEOUT).await;
        }
    })
    .await
    .expect("incumbent replacement channels open");
    for client in [&restoring, &incumbent] {
        assert_eq!(
            events_named(&client.events, "channel_open").len(),
            2 * channels,
            "all required channels reopen; {}",
            client.diagnostics()
        );
    }
    assert!(events_named(&restoring.events, "session_plan").len() >= 2);
    assert!(events_named(&incumbent.events, "session_plan").len() > plan_count);
    for (index, client) in [&mut restoring, &mut incumbent].into_iter().enumerate() {
        tokio::time::timeout(EVENT_TIMEOUT, async {
            while events_named(&client.events, "channel_message").len() < 2 {
                client.await_event("channel_message", EVENT_TIMEOUT).await;
            }
            if index == 0 {
                assert_eq!(
                    events_named(&client.events, "channel_message_sent").len(),
                    1,
                    "the fresh remote receipt must precede the held local send"
                );
                std::fs::write(&exchange, b"fresh exchange").unwrap();
            }
            while events_named(&client.events, "channel_message_sent").len() < 2 {
                client
                    .await_event("channel_message_sent", EVENT_TIMEOUT)
                    .await;
            }
        })
        .await
        .expect("fresh reliable exchange after restore");
        assert_eq!(events_named(&client.events, "channel_message").len(), 2);
        assert_eq!(
            events_named(&client.events, "channel_message_sent").len(),
            2
        );
        assert!(events_named(&client.events, "channel_message")
            .iter()
            .all(|event| event["label"] == RELIABLE));
    }
    if topology == "host" {
        for (index, client) in [&restoring, &incumbent].into_iter().enumerate() {
            let plans = events_named(&client.events, "session_plan");
            let latest = plans.last().unwrap();
            assert_eq!(latest["topology"], "host");
            assert_eq!(latest["transport"], "webrtc");
            assert_eq!(
                plan_peers(latest, &client.name),
                vec![(ids[1 - index].clone(), index == 0)]
            );
            assert_eq!(
                latest["host"], ids[1],
                "the survivor keeps its elected host role after restore"
            );
            let latest_opens: Vec<_> =
                events_named(&client.events[initial_log_lengths[index]..], "channel_open");
            let labels: BTreeSet<_> = latest_opens
                .iter()
                .map(|event| str_field(event, "label"))
                .collect();
            assert_eq!(
                labels,
                BTreeSet::from(["reliable", "ordered", "unreliable"])
            );
            let initial_generation = events_named(&client.events, "channel_open")[0]["generation"]
                .as_u64()
                .unwrap();
            let fresh_generations: BTreeSet<_> = latest_opens
                .iter()
                .map(|event| event["generation"].as_u64().unwrap())
                .collect();
            assert_eq!(fresh_generations.len(), 1);
            /* Restore replaces the Engine and its event receiver. Only the survivor
            retains an Engine whose local generation counter must advance. */
            if index == 1 {
                assert!(
                    !fresh_generations.contains(&initial_generation),
                    "the survivor must retire the old physical generation"
                );
            }
        }
    }
    std::fs::write(unreliable, b"unreliable").unwrap();
    for client in [&mut restoring, &mut incumbent] {
        client
            .await_event("success_criteria_met", EVENT_TIMEOUT)
            .await;
    }
    std::fs::write(success, b"success").unwrap();
    for (index, client) in [&mut restoring, &mut incumbent].into_iter().enumerate() {
        drain_expect_success(client).await;
        let expected = BTreeSet::from([ids[1 - index].as_str()]);
        assert_exchange_received_from(
            &client.events[initial_log_lengths[index]..],
            &client.name,
            &expected,
        );
        assert_exchange_sent_to(
            &client.events[initial_log_lengths[index]..],
            &client.name,
            &expected,
        );
        assert!(
            events_named(&client.events, "error").is_empty(),
            "{}",
            client.diagnostics()
        );
    }
    server.shutdown().await;
}

/// SIGTERM refuses a held restore with a bounded terminal error instead of
/// leaving the native process waiting for its ordinary success criteria.
#[cfg(unix)]
#[tokio::test]
async fn room_restore_during_server_drain_fails_closed_with_bounded_exit() {
    let _serial = acquire_serial().await;
    let mut server = spawn_server("relay").await;
    let url = server.v3_ws_url();
    let workdir = tempfile::tempdir().expect("draining restore workdir");
    let disconnect = workdir.path().join("disconnect");
    let resume = workdir.path().join("resume");
    let mut native = spawn_client_with_windows(
        &ClientSpec {
            name: "draining-restore",
            server_url: &url,
            game_name: "interop-draining-restore",
            join_code: None,
            peers: 1,
            exchange: false,
            relay_payload: None,
            extra_args: &[
                "--supported-topologies",
                "relay",
                "--supported-transports",
                "relay",
                "--reconnect-release-file",
                disconnect.to_str().unwrap(),
                "--reconnect-resume-file",
                resume.to_str().unwrap(),
            ],
        },
        workdir.path(),
        30,
        45,
    );
    native.await_event("room_joined", EVENT_TIMEOUT).await;
    std::fs::write(disconnect, b"disconnect").unwrap();
    native.await_event("reconnect_started", EVENT_TIMEOUT).await;
    server.begin_drain().await;
    std::fs::write(resume, b"resume").unwrap();
    let code = native.drain_to_exit(Duration::from_secs(20)).await;
    assert_eq!(
        code,
        2,
        "draining restore must fail with a protocol refusal; {}",
        native.diagnostics()
    );
    let errors = events_named(&native.events, "error");
    assert_eq!(
        errors.len(),
        1,
        "one terminal error; {}",
        native.diagnostics()
    );
    assert!(
        str_field(errors[0], "message").contains("ServerDraining"),
        "server must report its drain refusal; {}",
        native.diagnostics()
    );
    assert!(events_named(&native.events, "reconnected").is_empty());
    assert!(events_named(&native.events, "success_criteria_met").is_empty());
    server.shutdown().await;
}

/// Regression #923: only the initiator needs a local rebuild gate.
#[tokio::test]
async fn native_remote_retry_rebuilds_a_formed_peer_without_a_local_gate() {
    let _serial = acquire_serial().await;
    let server = spawn_server("host").await;
    let url = server.v3_ws_url();
    let workdir = tempfile::tempdir().unwrap();
    let rebuild = workdir.path().join("rebuild");
    let exchange = workdir.path().join("exchange");
    let success = workdir.path().join("success");
    let mut receiver = spawn_client(
        &ClientSpec {
            name: "retry-receiver",
            server_url: &url,
            game_name: "native-remote-retry",
            join_code: None,
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &[
                "--p2p-retry-count",
                "1",
                "--p2p-timeout-secs",
                "0",
                "--exchange-release-file",
                exchange.to_str().unwrap(),
                "--success-release-file",
                success.to_str().unwrap(),
            ],
        },
        workdir.path(),
    );
    let joined = receiver.await_event("room_created", EVENT_TIMEOUT).await;
    let code = str_field(&joined, "room_code").to_string();
    let mut sender = spawn_client(
        &ClientSpec {
            name: "retry-sender",
            server_url: &url,
            game_name: "native-remote-retry",
            join_code: Some(&code),
            peers: 2,
            exchange: true,
            relay_payload: None,
            extra_args: &[
                "--p2p-retry-count",
                "1",
                "--p2p-rebuild-release-file",
                rebuild.to_str().unwrap(),
                "--exchange-release-file",
                exchange.to_str().unwrap(),
                "--success-release-file",
                success.to_str().unwrap(),
            ],
        },
        workdir.path(),
    );
    tokio::join!(
        receiver.await_event("exchange_ready", EVENT_TIMEOUT),
        sender.await_event("exchange_ready", EVENT_TIMEOUT),
    );
    let sender_plan = single_event(&sender.events, "session_plan", &sender.name);
    assert_eq!(sender_plan["peers"][0]["initiate"], true);
    assert_eq!(
        single_event(&receiver.events, "session_plan", &receiver.name)["peers"][0]["initiate"],
        false
    );
    std::fs::write(&rebuild, b"rebuild").unwrap();
    use futures_util::FutureExt;
    let (receiver_retry, sender_retry) = tokio::join!(
        std::panic::AssertUnwindSafe(receiver.await_event("p2p_pair_reconnected", EVENT_TIMEOUT))
            .catch_unwind(),
        std::panic::AssertUnwindSafe(sender.await_event("p2p_pair_reconnected", EVENT_TIMEOUT))
            .catch_unwind(),
    );
    assert!(
        receiver_retry.is_ok() && sender_retry.is_ok(),
        "remote retry failed; receiver: {}; sender: {}",
        receiver.diagnostics(),
        sender.diagnostics()
    );
    for client in [&receiver, &sender] {
        assert_eq!(
            events_named(&client.events, "channel_open").len(),
            4,
            "{}",
            client.diagnostics()
        );
        assert!(events_named(&client.events, "channel_message_sent").is_empty());
    }
    std::fs::write(&exchange, b"exchange").unwrap();
    tokio::join!(
        receiver.await_event("success_criteria_met", EVENT_TIMEOUT),
        sender.await_event("success_criteria_met", EVENT_TIMEOUT),
    );
    for client in [&receiver, &sender] {
        assert_eq!(events_named(&client.events, "p2p_pair_connected").len(), 1);
        assert_eq!(
            events_named(&client.events, "p2p_pair_reconnected").len(),
            1
        );
        assert_eq!(
            events_named(&client.events, "channel_message_sent").len(),
            2
        );
        let messages = events_named(&client.events, "channel_message");
        assert_eq!(messages.len(), 2, "{}", client.diagnostics());
        let remote = player_id_of(
            &if client.name == receiver.name {
                &sender
            } else {
                &receiver
            }
            .events,
            "retry peer",
        );
        let labels: BTreeSet<_> = messages
            .iter()
            .map(|message| {
                assert_eq!(str_field(message, "peer"), remote);
                let payload: Value = serde_json::from_str(str_field(message, "text")).unwrap();
                assert_eq!(payload["from"], remote);
                assert_eq!(payload["channel"], message["label"]);
                assert_eq!(payload["seq"], 0);
                str_field(message, "label")
            })
            .collect();
        assert_eq!(labels, BTreeSet::from([RELIABLE, UNRELIABLE]));
        assert!(
            events_named(&client.events, "error").is_empty(),
            "{}",
            client.diagnostics()
        );
    }
    std::fs::write(&success, b"success").unwrap();
    let (receiver_exit, sender_exit) = tokio::join!(
        receiver.drain_to_exit(CLIENT_EXIT_TIMEOUT),
        sender.drain_to_exit(CLIENT_EXIT_TIMEOUT),
    );
    assert_eq!((receiver_exit, sender_exit), (0, 0));
}
