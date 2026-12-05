//! Compare process-wide allocators on the production relay fan-out path.
//!
//! This benchmark deliberately does not link an allocator. Run the same binary
//! once per allocator with `LD_PRELOAD` (Linux) so the only variable is the
//! allocator itself:
//!
//! ```text
//! cargo build --locked --release --bench relay_allocator_runtime \
//!   --features allocation-tracking
//! target/release/deps/relay_allocator_runtime-* --samples 5
//! LD_PRELOAD=/lib/aarch64-linux-gnu/libjemalloc.so.2 \
//!   target/release/deps/relay_allocator_runtime-* --samples 5
//! LD_PRELOAD=/lib/aarch64-linux-gnu/libmimalloc.so.2 \
//!   target/release/deps/relay_allocator_runtime-* --samples 5
//! ```
//!
//! The workload drives the production JSON relay handoff
//! (`broadcast_game_data_with`), the production outbound queues, and the
//! production per-recipient frame projection on a multi-thread Tokio runtime.
//! Producers parse a JSON payload and fan it out; recipients materialize and
//! drop the projected frame on other worker threads. That cross-thread drop is
//! the allocation pattern the allocator comparison is meant to expose.
//!
//! The default shape is intentionally small enough for a routine local probe.
//! Use `--players`, `--producers`, `--workers`, `--samples`, and `--sample-ms`
//! to widen it on a dedicated capacity host.

use signal_fish_server::config::defaults::MAX_OUTBOUND_MESSAGE_SIZE;
use signal_fish_server::coordination::allocation_benchmark::{
    channel_with_metrics, OutboundPayload, OutboundReceiver, OutboundSender,
};
use signal_fish_server::coordination::{
    ClientDeliveryHandle, ConnectionCloseSignal, MessageCoordinator,
};
use signal_fish_server::metrics::ServerMetrics;
use signal_fish_server::protocol::{
    DeliveryClass, GameDataEncoding, LobbyState, PlayerId, RoomId, ServerMessage,
    SpectatorJoinedPayload,
};
use signal_fish_server::server::allocation_benchmark::broadcast_game_data_with;
use signal_fish_server::server::InMemoryMessageCoordinator;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Builder;

const DATA_CAPACITY: usize = 4_096;
const CONTROL_CAPACITY: usize = 8;
const WARMUP: Duration = Duration::from_millis(400);
const PRODUCER_STOP_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Drive the production relay handoff, outbound queues, and projection.
    Relay,
    /// Positive control: allocate a payload on a producer worker and drop it
    /// on a consumer worker without any production routing or serialization.
    Handoff,
}

impl Mode {
    const fn name(self) -> &'static str {
        match self {
            Self::Relay => "relay",
            Self::Handoff => "handoff",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Config {
    mode: Mode,
    players: usize,
    producers: usize,
    workers: usize,
    samples: usize,
    sample: Duration,
    payload_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Relay,
            players: 16,
            producers: 4,
            workers: 8,
            samples: 5,
            sample: Duration::from_millis(2_000),
            payload_bytes: 256,
        }
    }
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut config = Self::default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--mode" => {
                    config.mode = match value()?.as_str() {
                        "relay" => Mode::Relay,
                        "handoff" => Mode::Handoff,
                        other => return Err(format!("{arg}: unknown mode {other:?}")),
                    }
                }
                "--payload-bytes" => {
                    config.payload_bytes = value()?
                        .parse()
                        .map_err(|error| format!("{arg}: {error}"))?
                }
                "--players" => {
                    config.players = value()?
                        .parse()
                        .map_err(|error| format!("{arg}: {error}"))?
                }
                "--producers" => {
                    config.producers = value()?
                        .parse()
                        .map_err(|error| format!("{arg}: {error}"))?
                }
                "--workers" => {
                    config.workers = value()?
                        .parse()
                        .map_err(|error| format!("{arg}: {error}"))?
                }
                "--samples" => {
                    config.samples = value()?
                        .parse()
                        .map_err(|error| format!("{arg}: {error}"))?
                }
                "--sample-ms" => {
                    config.sample = Duration::from_millis(
                        value()?
                            .parse()
                            .map_err(|error| format!("{arg}: {error}"))?,
                    )
                }
                "--help" | "-h" => {
                    println!(
                        "relay_allocator_runtime [--mode relay|handoff] [--players N] \
                         [--producers N] [--workers N] [--samples N] [--sample-ms N] \
                         [--payload-bytes N]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        if config.players < 2 {
            return Err("--players must be at least 2".to_string());
        }
        if config.producers == 0 || config.producers >= config.players {
            return Err("--producers must be in 1..players".to_string());
        }
        if config.workers == 0 {
            return Err("--workers must be positive".to_string());
        }
        if config.samples == 0 {
            return Err("--samples must be positive".to_string());
        }
        if config.payload_bytes == 0 {
            return Err("--payload-bytes must be positive".to_string());
        }
        Ok(config)
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    sends: u64,
    deliveries: u64,
    elapsed: Duration,
    cpu: Option<Duration>,
}

impl Sample {
    fn sends_per_sec(self) -> f64 {
        self.sends as f64 / self.elapsed.as_secs_f64()
    }

    fn deliveries_per_sec(self) -> f64 {
        self.deliveries as f64 / self.elapsed.as_secs_f64()
    }

    fn cpu_ms(&self) -> Option<f64> {
        self.cpu.map(|cpu| cpu.as_secs_f64() * 1_000.0)
    }

    fn cpu_us_per_delivery(&self) -> Option<f64> {
        let cpu = self.cpu?;
        (self.deliveries > 0).then(|| cpu.as_secs_f64() * 1_000_000.0 / self.deliveries as f64)
    }
}

/// Allocator mapped into this process, so a CSV cannot be mislabeled by an
/// environment mistake.
fn loaded_allocator() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        if maps.contains("jemalloc") {
            return "jemalloc";
        }
        if maps.contains("mimalloc") {
            return "mimalloc";
        }
        "system"
    }
    #[cfg(not(target_os = "linux"))]
    {
        "unknown"
    }
}

/// Process-wide CPU time (`utime + stime`) from the Linux `USER_HZ` tick
/// counters. The comparison host is Linux because `LD_PRELOAD` swaps the
/// allocator; other hosts report an absent CPU column instead of a guess.
fn process_cpu() -> Option<Duration> {
    #[cfg(target_os = "linux")]
    {
        const USER_HZ: f64 = 100.0;
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        let after_comm = stat.rsplit_once(')').map(|(_, rest)| rest)?;
        let fields = after_comm.split_whitespace().collect::<Vec<_>>();
        let utime = fields.get(11)?.parse::<u64>().ok()?;
        let stime = fields.get(12)?.parse::<u64>().ok()?;
        let seconds = (utime.checked_add(stime)? as f64) / USER_HZ;
        Some(Duration::from_secs_f64(seconds))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn main() {
    let config = Config::parse().unwrap_or_else(|error| {
        eprintln!("relay_allocator_runtime: {error}");
        std::process::exit(2);
    });
    println!(
        "config,allocator,mode,players,producers,workers,samples,sample_ms,payload_bytes\n\
         config,{},{},{},{},{},{},{},{}",
        loaded_allocator(),
        config.mode.name(),
        config.players,
        config.producers,
        config.workers,
        config.samples,
        config.sample.as_millis(),
        config.payload_bytes
    );
    let mut failures = 0;
    for index in 0..config.samples {
        match run_sample(config) {
            Ok(sample) => println!(
                "sample,{index},{},{},{:.3},{:.0},{:.0},{},{:.3}",
                sample.sends,
                sample.deliveries,
                sample.elapsed.as_secs_f64(),
                sample.sends_per_sec(),
                sample.deliveries_per_sec(),
                sample
                    .cpu_ms()
                    .map(|cpu| format!("{cpu:.0}"))
                    .unwrap_or_else(|| "n/a".to_string()),
                sample
                    .cpu_us_per_delivery()
                    .map(|cpu| format!("{cpu:.3}"))
                    .unwrap_or_else(|| "n/a".to_string())
            ),
            Err(error) => {
                failures += 1;
                eprintln!("sample {index} failed: {error}");
            }
        }
    }
    if failures > 0 {
        std::process::exit(1);
    }
}

fn run_sample(config: Config) -> Result<Sample, String> {
    match config.mode {
        Mode::Relay => run_relay_sample(config),
        Mode::Handoff => run_handoff_sample(config),
    }
}

fn run_relay_sample(config: Config) -> Result<Sample, String> {
    let runtime = Builder::new_multi_thread()
        .worker_threads(config.workers)
        .enable_all()
        .build()
        .map_err(|error| format!("build runtime: {error}"))?;
    let metrics = Arc::new(ServerMetrics::new());
    let coordinator = Arc::new(InMemoryMessageCoordinator::with_delivery_policy(
        Duration::from_secs(30),
        Arc::clone(&metrics),
    ));
    let room_id = RoomId::from_u128(0x1909);
    let players: Vec<PlayerId> = (0..config.players)
        .map(|index| PlayerId::from_u128(0x1909_0000 + index as u128))
        .collect();
    let payload: serde_json::Value = serde_json::json!({
        "tick": 7,
        "input": [1, -1, 0],
        "snapshot": "x".repeat(config.payload_bytes),
        "nested": {"health": 100, "position": [1.5, 2.5, 3.5]},
    });
    let payload_json = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;

    runtime.block_on(async move {
        let mut receivers = Vec::with_capacity(config.players);
        for player_id in &players {
            let (sender, receiver) = classified_room_queue(
                Arc::clone(&metrics),
                *player_id,
                room_id,
                DATA_CAPACITY,
                CONTROL_CAPACITY,
            );
            coordinator
                .register_local_client(
                    *player_id,
                    Some(room_id),
                    ClientDeliveryHandle::classified_for_allocation_benchmark(
                        sender,
                        1,
                        ConnectionCloseSignal::detached(),
                    ),
                )
                .await
                .map_err(|error| format!("register local client: {error}"))?;
            receivers.push(receiver);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let deliveries = Arc::new(AtomicU64::new(0));
        let mut consumers = Vec::with_capacity(receivers.len());
        for receiver in receivers {
            consumers.push(tokio::spawn(consume(receiver, Arc::clone(&deliveries))));
        }

        tokio::time::sleep(WARMUP).await;
        deliveries.store(0, Ordering::Relaxed);
        let cpu_before = process_cpu();
        let started = Instant::now();
        let mut producers = Vec::with_capacity(config.producers);
        for index in 0..config.producers {
            producers.push(tokio::spawn(produce(
                index,
                players.clone(),
                Arc::clone(&coordinator),
                Arc::clone(&metrics),
                room_id,
                payload_json.clone(),
                Arc::clone(&stop),
            )));
        }

        tokio::time::sleep(config.sample).await;
        stop.store(true, Ordering::Release);
        let mut sends = 0;
        for producer in producers {
            match tokio::time::timeout(PRODUCER_STOP_GRACE, producer).await {
                Ok(Ok(count)) => sends += count,
                Ok(Err(error)) => return Err(format!("producer task: {error}")),
                Err(_) => return Err("producer did not stop inside the grace window".to_string()),
            }
        }
        let elapsed = started.elapsed();
        // Close every registered queue, then let each consumer drain its
        // accepted work before the delivery denominator and CPU snapshot are
        // taken. The send window stays the throughput denominator; the drain
        // CPU is charged to the deliveries that caused it.
        drop(coordinator);
        for consumer in consumers {
            consumer
                .await
                .map_err(|error| format!("consumer task: {error}"))?;
        }
        let deliveries = deliveries.load(Ordering::Relaxed);
        let expected = sends.saturating_mul((config.players - 1) as u64);
        if deliveries != expected {
            return Err(format!(
                "relay delivery count mismatch: {deliveries} drained, expected {expected} \
                 from {sends} sends across {} recipients",
                config.players - 1
            ));
        }
        Ok(Sample {
            sends,
            deliveries,
            elapsed,
            cpu: process_cpu()
                .zip(cpu_before)
                .map(|(after, before)| after.saturating_sub(before)),
        })
    })
}

async fn produce(
    index: usize,
    players: Vec<PlayerId>,
    coordinator: Arc<InMemoryMessageCoordinator>,
    metrics: Arc<ServerMetrics>,
    room_id: RoomId,
    payload_json: Vec<u8>,
    stop: Arc<AtomicBool>,
) -> u64 {
    let sender_id = players[index];
    let mut seq = 0_u64;
    let mut sends = 0_u64;
    while !stop.load(Ordering::Acquire) {
        seq = seq.saturating_add(1);
        // Match the socket ingress path: parse a fresh JSON tree on the
        // producer worker, then let the last recipient drop it on a consumer
        // worker.
        let Ok(data) = serde_json::from_slice::<serde_json::Value>(&payload_json) else {
            break;
        };
        if broadcast_game_data_with(
            coordinator.as_ref(),
            metrics.as_ref(),
            &sender_id,
            &room_id,
            move || {
                Some(ServerMessage::GameData {
                    from_player: sender_id,
                    data,
                    seq: Some(seq),
                    epoch: Some(u32::try_from(index).unwrap_or(u32::MAX).saturating_add(1)),
                    class: Some(DeliveryClass::Reliable),
                    key: None,
                })
            },
        )
        .await
        .is_err()
        {
            break;
        }
        sends = sends.saturating_add(1);
    }
    sends
}

async fn consume(receiver: OutboundReceiver, deliveries: Arc<AtomicU64>) {
    let mut receiver = receiver;
    while let Ok(Some(queued)) = receiver.recv().await {
        match queued.payload {
            OutboundPayload::Data(delivery) => {
                let projected =
                    signal_fish_server::websocket::allocation_benchmark::materialize_game_data(
                        &delivery,
                        true,
                        GameDataEncoding::Json,
                    )
                    .expect("production relay projection must succeed");
                black_box(projected.frame);
            }
            OutboundPayload::Message(message) => {
                let projected =
                    signal_fish_server::websocket::allocation_benchmark::materialize_player_event(
                        message.as_ref(),
                        true,
                        MAX_OUTBOUND_MESSAGE_SIZE,
                    )
                    .expect("production control projection must succeed");
                black_box(projected);
            }
            OutboundPayload::DeliveryReport(_) => {}
        }
        deliveries.fetch_add(1, Ordering::Relaxed);
    }
}

fn classified_room_queue(
    metrics: Arc<ServerMetrics>,
    player_id: PlayerId,
    room_id: RoomId,
    data_capacity: usize,
    control_capacity: usize,
) -> (OutboundSender, OutboundReceiver) {
    let (sender, mut receiver) = channel_with_metrics(data_capacity, control_capacity, metrics);
    sender.set_protocol_version(3);
    let transition = Arc::new(ServerMessage::SpectatorJoined(Box::new(
        SpectatorJoinedPayload {
            room_id,
            room_code: "ALLOC1".to_string(),
            spectator_id: player_id,
            game_name: "allocator-research".to_string(),
            current_players: Vec::new(),
            current_spectators: Vec::new(),
            lobby_state: LobbyState::Waiting,
            reason: None,
        },
    )));
    let outcome = sender
        .try_enqueue_transition(transition, 1)
        .expect("room transition must fit the fresh control queue");
    assert!(outcome.enqueued, "room transition must be queued");
    let barrier = receiver
        .try_recv()
        .expect("room transition barrier must be available");
    assert!(
        matches!(barrier.payload, OutboundPayload::Message(_)),
        "room transition must materialize as a control message"
    );
    (sender, receiver)
}

/// Positive control for the allocator comparison.
///
/// Producers allocate a payload on their worker thread and send it to a
/// consumer worker, which drops it. This is the cross-thread allocate/free
/// shape from the cited allocator-contention report, with no production
/// routing, parsing, or serialization in the way. If an alternative allocator
/// cannot beat the system allocator here, the production result below cannot
/// distinguish "the relay path is allocation-light" from "this host does not
/// reproduce the contention".
fn run_handoff_sample(config: Config) -> Result<Sample, String> {
    let runtime = Builder::new_multi_thread()
        .worker_threads(config.workers)
        .enable_all()
        .build()
        .map_err(|error| format!("build runtime: {error}"))?;
    runtime.block_on(async move {
        let mut senders = Vec::with_capacity(config.players);
        let mut consumers = Vec::with_capacity(config.players);
        let deliveries = Arc::new(AtomicU64::new(0));
        for _ in 0..config.players {
            let (sender, receiver) = tokio::sync::mpsc::channel::<Vec<u8>>(1_024);
            senders.push(sender);
            consumers.push(tokio::spawn(handoff_consume(
                receiver,
                Arc::clone(&deliveries),
            )));
        }

        let stop = Arc::new(AtomicBool::new(false));
        tokio::time::sleep(WARMUP).await;
        deliveries.store(0, Ordering::Relaxed);
        let cpu_before = process_cpu();
        let started = Instant::now();
        let mut producers = Vec::with_capacity(config.producers);
        for index in 0..config.producers {
            producers.push(tokio::spawn(handoff_produce(
                index,
                senders.clone(),
                Arc::clone(&stop),
                config.payload_bytes,
            )));
        }

        tokio::time::sleep(config.sample).await;
        stop.store(true, Ordering::Release);
        let mut sends = 0;
        for producer in producers {
            match tokio::time::timeout(PRODUCER_STOP_GRACE, producer).await {
                Ok(Ok(count)) => sends += count,
                Ok(Err(error)) => return Err(format!("handoff producer task: {error}")),
                Err(_) => return Err("handoff producer did not stop in time".to_string()),
            }
        }
        let elapsed = started.elapsed();
        // Drop the last senders so every consumer drains its accepted payloads
        // and exits before the denominator is sampled.
        drop(senders);
        for consumer in consumers {
            consumer
                .await
                .map_err(|error| format!("handoff consumer task: {error}"))?;
        }
        let deliveries = deliveries.load(Ordering::Relaxed);
        if deliveries != sends {
            return Err(format!(
                "handoff delivery count mismatch: {deliveries} drained, expected {sends}"
            ));
        }
        Ok(Sample {
            sends,
            deliveries,
            elapsed,
            cpu: process_cpu()
                .zip(cpu_before)
                .map(|(after, before)| after.saturating_sub(before)),
        })
    })
}

async fn handoff_produce(
    index: usize,
    senders: Vec<tokio::sync::mpsc::Sender<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    payload_bytes: usize,
) -> u64 {
    let mut sends = 0_u64;
    let mut next = index % senders.len();
    while !stop.load(Ordering::Acquire) {
        let mut payload = Vec::with_capacity(payload_bytes);
        payload.resize(payload_bytes, u8::try_from(index % 251).unwrap_or(0));
        if payload_bytes >= 8 {
            payload[..8].copy_from_slice(&sends.to_le_bytes());
        }
        if senders[next].send(payload).await.is_err() {
            break;
        }
        next = (next + 1) % senders.len();
        sends = sends.saturating_add(1);
    }
    sends
}

async fn handoff_consume(
    mut receiver: tokio::sync::mpsc::Receiver<Vec<u8>>,
    deliveries: Arc<AtomicU64>,
) {
    while let Some(payload) = receiver.recv().await {
        black_box(payload.len());
        deliveries.fetch_add(1, Ordering::Relaxed);
    }
}
