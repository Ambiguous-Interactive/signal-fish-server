//! Runner inputs for the C2 capacity runner (issue #648).
//!
//! Every field is a registered contract input
//! (`docs/development/arm-capacity-audit.md`, "C2 first runner PR"): endpoint,
//! seed, room/player count, protocol/encoding, payload bytes, sender rate,
//! delivery class, warm-up, duration, churn/reconnect schedule, and output
//! directory. The config is intentionally the ONLY place a run is shaped: the
//! schedule is a pure function of the seed plus these fields, so a manifest
//! recorded with this config reproduces the exact workload.
//!
//! Slice boundary: [`ChurnSchedule`] carries the reconnect-burst storm (the
//! C3 reconnect cell) and the room-replacement schedule (the C3 churn
//! cell) as of the fourth runner PR; [`DeliveryClass`] carries the full
//! latest/volatile contract; [`Experiment`] carries the unsupported-format
//! contract experiment (the seventh runner PR). The input surface exists so
//! later slices extend the enums instead of reshaping every call site.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

/// Wire protocol and encoding a run's clients speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Encoding {
    /// v2 clients: join directly over `/v2/ws`, JSON frames.
    V2Json,
    /// v3 clients: `Authenticate` + `ProtocolInfo` negotiation over `/v3/ws`,
    /// JSON frames.
    V3Json,
    /// v3 clients that negotiate MessagePack game data over `/v3/ws` (#2042).
    /// Each game-data message is a binary frame that holds a MessagePack
    /// ledger map; each delivery arrives in the server's v3 binary envelope.
    /// Control messages stay JSON text. Binary frames carry no delivery
    /// class, so these runs use the reliable class only.
    V3MessagePack,
    /// v3 clients that negotiate MessagePack game data and the
    /// `compact_game_data` capability over `/v3/ws` (#2049). Each game-data
    /// message is a compact client frame around the same MessagePack ledger
    /// as `V3MessagePack`; each delivery arrives as a compact server frame
    /// that names its sender by sender index. Compact frames carry the
    /// delivery class, so every class runs. Control messages stay JSON text.
    /// The server must enable `protocol.enable_compact_game_data`.
    V3Compact,
}

impl Encoding {
    /// The URL path of this encoding's WebSocket endpoint.
    pub fn ws_path(self) -> &'static str {
        match self {
            Encoding::V2Json => "/v2/ws",
            Encoding::V3Json | Encoding::V3MessagePack | Encoding::V3Compact => "/v3/ws",
        }
    }

    /// The peers negotiate protocol v3 (`Authenticate` + `ProtocolInfo`).
    pub fn is_v3(self) -> bool {
        match self {
            Encoding::V2Json => false,
            Encoding::V3Json | Encoding::V3MessagePack | Encoding::V3Compact => true,
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "v2-json" => Ok(Encoding::V2Json),
            "v3-json" => Ok(Encoding::V3Json),
            "v3-msgpack" => Ok(Encoding::V3MessagePack),
            "v3-compact" => Ok(Encoding::V3Compact),
            other => Err(format!(
                "unsupported encoding {other:?} (expected \"v2-json\", \"v3-json\", \
                 \"v3-msgpack\", or \"v3-compact\")"
            )),
        }
    }
}

/// Delivery class under measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeliveryClass {
    /// Reliable, ordered, exactly-once fan-out: the primary capacity ceiling.
    Reliable,
    /// Keyed newest-value fan-out: a newer value for the same key supersedes
    /// the still-undelivered predecessor. Every omitted sequence must arrive
    /// as an exact server-stamped gap report (`latest_superseded` or
    /// `latest_dropped_full`), never as silence.
    Latest,
    /// Opportunistic fan-out with no sender backpressure: under pressure the
    /// oldest queued volatile message is evicted. Every omitted sequence must
    /// arrive as an exact `volatile_dropped` gap report, never as silence.
    Volatile,
}

impl DeliveryClass {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "reliable" => Ok(DeliveryClass::Reliable),
            "latest" => Ok(DeliveryClass::Latest),
            "volatile" => Ok(DeliveryClass::Volatile),
            other => Err(format!(
                "unsupported delivery class {other:?} (expected \"reliable\", \"latest\", \
                 or \"volatile\")"
            )),
        }
    }
}

/// How the senders of one room place their sends inside each period.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SendAlignment {
    /// Each send gets its own seed-derived jitter, so senders do not emit in
    /// lockstep.
    #[default]
    Jittered,
    /// Game-tick traffic: send k of every sender in a room is due at the same
    /// instant. Each room has its own seed-derived phase below a tenth of the
    /// period, so rooms do not share one global tick.
    TickAligned,
    /// Tick-aligned sends whose room phases span the whole period (#2016),
    /// as rooms that start at independent times do. At 1 Hz, `TickAligned`
    /// puts every room's tick in the first 100 ms of each second.
    TickSpread,
}

impl SendAlignment {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "jittered" => Ok(SendAlignment::Jittered),
            "tick-aligned" => Ok(SendAlignment::TickAligned),
            "tick-spread" => Ok(SendAlignment::TickSpread),
            other => Err(format!(
                "unsupported send alignment {other:?} (expected \"jittered\", \"tick-aligned\" \
                 or \"tick-spread\")"
            )),
        }
    }

    /// Whether the senders of a room share each send instant.
    pub fn is_tick(self) -> bool {
        matches!(self, SendAlignment::TickAligned | SendAlignment::TickSpread)
    }
}

/// The shape of the application payload around the ledger fields. Every
/// shape is compact JSON with sorted keys and exactly `payload_bytes` long.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PayloadShape {
    /// One ASCII `padding` string fills the payload.
    #[default]
    Padding,
    /// An `entities` array of small objects with float fields fills the
    /// payload. The `padding` string takes the remaining bytes.
    FloatHeavy,
}

impl PayloadShape {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "padding" => Ok(PayloadShape::Padding),
            "float-heavy" => Ok(PayloadShape::FloatHeavy),
            other => Err(format!(
                "unsupported payload shape {other:?} (expected \"padding\" or \"float-heavy\")"
            )),
        }
    }
}

/// A game-data codec arm (#2058): each compact frame carries a codec
/// section, and its body is the compressed payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecArm {
    /// `zstd`: one zstd frame per payload.
    Zstd,
    /// `zstd_stream`: one zstd stream per sender session.
    ZstdStream,
}

impl CodecArm {
    /// The arm of `CAPACITY_RUNNER_CODEC`; `none` is no arm.
    fn parse(raw: &str) -> Result<Option<Self>, String> {
        match raw {
            "none" => Ok(None),
            "zstd" => Ok(Some(Self::Zstd)),
            "zstd_stream" => Ok(Some(Self::ZstdStream)),
            other => Err(format!(
                "CAPACITY_RUNNER_CODEC: unsupported codec {other:?} (expected \"none\", \"zstd\" \
                 or \"zstd_stream\")"
            )),
        }
    }

    /// The codec on the wire.
    pub fn wire(self) -> signal_fish_server::protocol::compact::GameDataCodec {
        use signal_fish_server::protocol::compact::GameDataCodec;
        match self {
            Self::Zstd => GameDataCodec::Zstd,
            Self::ZstdStream => GameDataCodec::ZstdStream,
        }
    }
}

/// A game-data batch arm (#2050): each send is several messages in one
/// batch frame (the codec section's B bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchArm {
    /// Per-tick batching: a corpus sender sends each tick of its track (the
    /// messages whose capture gaps are at most
    /// [`crate::corpus::TICK_GAP_US`]) as one batch frame.
    Ticks,
}

impl BatchArm {
    /// The arm of `CAPACITY_RUNNER_BATCH`; `none` is no arm.
    fn parse(raw: &str) -> Result<Option<Self>, String> {
        match raw {
            "none" => Ok(None),
            "ticks" => Ok(Some(Self::Ticks)),
            other => Err(format!(
                "CAPACITY_RUNNER_BATCH: unsupported batch arm {other:?} (expected \"none\" or \
                 \"ticks\")"
            )),
        }
    }
}

/// A labeled contract experiment: a run whose validation contract differs
/// from the plain delivery-class semantics. Experiments are separate,
/// labeled contract cells — their numbers are never read as capacity
/// measurements of the default contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Experiment {
    /// The unsupported-conversion contract experiment: peer 0 of every room
    /// negotiates the opaque `rkyv` game-data format and sends binary
    /// frames; every other peer stays JSON. The opaque sender's stream must
    /// reach NO cross-format recipient as a payload — every omitted
    /// sequence arrives as an exact `unsupported_format` gap report plus
    /// the per-sender rate-limited advisory — while the JSON peers' text
    /// streams stay exactly-once reliable for every recipient, the opaque
    /// sender included (the text relay lane is format-blind).
    UnsupportedFormat,
}

impl Experiment {
    /// The label written into the manifest and summary, so an experiment's
    /// artifacts can never be mistaken for a default-contract run.
    pub fn label(self) -> &'static str {
        match self {
            Experiment::UnsupportedFormat => "unsupported-format",
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "unsupported-format" => Ok(Experiment::UnsupportedFormat),
            other => Err(format!(
                "unsupported experiment {other:?} (expected \"unsupported-format\")"
            )),
        }
    }
}

/// Churn / reconnect schedule a run layers over the steady workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ChurnSchedule {
    /// No churn: every client joins once and stays connected.
    None,
    /// Reconnect storm (the C3 reconnect-burst cell): at `start` into the
    /// run, the sockets of a seed-chosen `fraction_percent` of all peers
    /// close; each victim rejoins with a fresh connection at a seed-staggered
    /// instant inside `[start, start + window)`. A rejoin seats a fresh
    /// incarnation, so every victim's relay stream resumes as a new stream —
    /// the delivery contract the oracle validates across the storm.
    ReconnectBurst {
        /// Percentage of peers victimized (1-100; C3 cells use 10 and 50).
        fraction_percent: u32,
        /// Time into the run (from the epoch, warm-up included) when the
        /// victims' sockets close.
        #[serde(with = "duration_micros")]
        start: Duration,
        /// Reconnect stagger window. Every victim is back inside it, and the
        /// whole storm must complete inside the scheduled-send span. The
        /// default stays strictly below the default generator-lag bound
        /// (250 ms), so the default env config is runnable.
        #[serde(with = "duration_micros")]
        window: Duration,
    },
    /// Room-replacement churn (the C3 churn cell): on every wave
    /// `start + k * interval`, a seed-chosen `fraction_percent` of whole
    /// ROOMS cycles — every member's socket closes at the wave instant and
    /// rejoins, staggered inside the window, into the room's NEXT generation
    /// (a fresh room code, so the old room is torn down and a new one is
    /// created) — while the other rooms keep serving uninterrupted.
    RoomReplacement {
        /// Percentage of rooms replaced per wave (1-100; the C3 cell uses
        /// 10 per minute).
        fraction_percent: u32,
        /// Time into the run when the first wave fires.
        #[serde(with = "duration_micros")]
        start: Duration,
        /// Rejoin stagger window inside a wave. Every replaced room's
        /// members are back inside it, the whole wave must complete inside
        /// the scheduled-send span, and waves must not overlap
        /// (`window < interval`). The default stays strictly below the
        /// default generator-lag bound (250 ms), so the default env config
        /// is runnable.
        #[serde(with = "duration_micros")]
        window: Duration,
        /// Time between consecutive waves. Waves fire at
        /// `start + k * interval` while they fit the scheduled-send span.
        #[serde(with = "duration_micros")]
        interval: Duration,
    },
}

impl ChurnSchedule {
    /// The default burst shape: shared by the `CHURN=reconnect-burst`
    /// parser and the per-field env overrides, so the two paths cannot
    /// drift apart.
    pub(crate) fn reconnect_burst_default() -> Self {
        ChurnSchedule::ReconnectBurst {
            fraction_percent: 50,
            start: Duration::from_millis(300),
            window: Duration::from_millis(200),
        }
    }

    /// The default room-replacement shape: shared by the
    /// `CHURN=room-replacement` parser and the per-field env overrides, so
    /// the two paths cannot drift apart. The window sits strictly below
    /// both the interval (waves never overlap) and the default
    /// generator-lag bound (250 ms).
    pub(crate) fn room_replacement_default() -> Self {
        ChurnSchedule::RoomReplacement {
            fraction_percent: 10,
            start: Duration::from_millis(500),
            window: Duration::from_millis(200),
            interval: Duration::from_millis(500),
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "none" => Ok(ChurnSchedule::None),
            "reconnect-burst" => Ok(ChurnSchedule::reconnect_burst_default()),
            "room-replacement" => Ok(ChurnSchedule::room_replacement_default()),
            other => Err(format!(
                "unsupported churn schedule {other:?} (expected \"none\", \
                 \"reconnect-burst\", or \"room-replacement\"; shape the burst with \
                 CHURN_FRACTION_PERCENT, CHURN_START_MS, and CHURN_WINDOW_MS, and the \
                 replacement with those plus CHURN_INTERVAL_MS)"
            )),
        }
    }

    /// The variant's rejoin stagger window, whatever the shape.
    pub(crate) fn window(&self) -> Option<Duration> {
        match *self {
            ChurnSchedule::None => None,
            ChurnSchedule::ReconnectBurst { window, .. }
            | ChurnSchedule::RoomReplacement { window, .. } => Some(window),
        }
    }
}

/// A one-shot sender pause used by the scheduled-send-latency negative
/// control: after each sender has sent `after_seq` messages, it pauses for
/// `duration` before continuing its schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SendPause {
    pub after_seq: u64,
    #[serde(with = "duration_micros")]
    pub duration: Duration,
}

/// Operator-captured external deployment identity and config snapshot.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalHostEvidence {
    pub endpoint: String,
    pub host: String,
    /// Operator identifier for the unchanged server deployment during the run.
    pub deployment: String,
    pub collected_at_rfc3339: String,
    /// Complete redacted snapshot from `--print-config-evidence`.
    pub effective: Value,
    pub effective_sha256: String,
    /// Digest of the full loaded config, including secrets. Host-declared:
    /// replay cannot recompute this hash from a redacted snapshot.
    pub loaded_sha256: String,
    pub binary_sha256: String,
    pub binary_bytes: u64,
    /// Referenced authentication and active TLS files, keyed by config field.
    pub file_sha256: std::collections::BTreeMap<String, String>,
}

/// Complete input set for one run, including embedded external host evidence.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunConfig {
    /// Connect to an existing server (`ws://host:port`) instead of spawning
    /// the compiled binary. `None` spawns the binary on a fresh port.
    pub endpoint: Option<String>,
    #[serde(default)]
    pub external_host_evidence: Option<ExternalHostEvidence>,
    /// Seed for the deterministic send schedule (jitter and phase placement).
    pub seed: u64,
    pub rooms: u32,
    pub players_per_room: u32,
    pub encoding: Encoding,
    /// Exact compact JSON bytes of GameData.data, including ledger metadata
    /// (`v3-msgpack` and `v3-compact`: exact MessagePack bytes of the binary
    /// payload).
    pub payload_bytes: u32,
    /// The JSON shape that fills `payload_bytes`.
    #[serde(default)]
    pub payload_shape: PayloadShape,
    /// The game-like payload model (#2058). `Some` replaces the ledger
    /// payloads: each sender sends its model frames in order at the mean
    /// rate of its role, and `payload_bytes`, `payload_shape` and
    /// `send_rate_per_sender` do not apply. Needs `v3-compact`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_model: Option<crate::game_model::ModelPreset>,
    /// A captured session to replay (#2058). `Some` replaces the ledger
    /// payloads as a payload model does: player `p` sends the frames of
    /// track `p % tracks` in order at the track's mean rate. The file stays
    /// outside the repository; the config records its digest and tracks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_corpus: Option<crate::corpus::CorpusSpec>,
    /// The game-data codec arm (#2058). `Some` negotiates the codec and
    /// sends every payload in a codec frame; receivers decode it, and sends
    /// and receipts record a payload digest. Needs `v3-compact` and a
    /// server with `protocol.enable_game_data_codecs` on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_data_codec: Option<CodecArm>,
    /// The game-data batch arm (#2050). `Some` sends each tick of a corpus
    /// track as one batch frame; the corpus records the ticks. Needs a codec
    /// arm (the batch bit is in the codec section) and a payload corpus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_data_batch: Option<BatchArm>,
    /// Messages per second per sender.
    pub send_rate_per_sender: f64,
    /// How the senders of one room place their sends inside each period.
    #[serde(default)]
    pub send_alignment: SendAlignment,
    pub delivery_class: DeliveryClass,
    /// The labeled contract experiment this run executes (`None` is a
    /// default-contract run). Serialized into the manifest and echoed into
    /// the summary, so an experiment's artifacts are always identifiable.
    #[serde(default)]
    pub experiment: Option<Experiment>,
    /// Traffic sent before the measurement window. Warm-up deliveries are
    /// completeness-checked but excluded from the latency histogram.
    #[serde(with = "duration_micros")]
    pub warmup: Duration,
    /// Measured window length.
    #[serde(with = "duration_micros")]
    pub duration: Duration,
    pub churn: ChurnSchedule,
    /// Directory receiving the run artifacts (manifest, deliveries, intervals,
    /// summary, histogram).
    pub output_dir: PathBuf,
    /// Scheduled-send lag above which the generator (not the server) is
    /// declared saturated and the run is invalidated.
    #[serde(with = "duration_micros")]
    pub generator_lag_bound: Duration,
    /// Quiet wait after the last scheduled send before the oracle runs.
    #[serde(with = "duration_micros")]
    pub drain_grace: Duration,
    /// Interval between server resource samples (scrape + RSS).
    #[serde(with = "duration_micros")]
    pub sample_interval: Duration,
    /// Adds bounded receipt-stage timing diagnostics in a separate sidecar.
    #[serde(default, skip_serializing_if = "receipt_timings_disabled")]
    pub receipt_timings: bool,
    /// Maximum planned send records plus recipient delivery records.
    /// This is a workload admission budget, not a process RSS limit.
    #[serde(
        default = "default_planned_record_budget",
        skip_serializing_if = "planned_record_budget_is_default"
    )]
    pub planned_record_budget: u64,
    /// Sum of configured application payload bytes for one retained payload
    /// per sender. This admission budget excludes serialization copies,
    /// socket queues, server buffers, and retained validation records.
    #[serde(
        default = "default_sender_payload_budget_bytes",
        skip_serializing_if = "sender_payload_budget_is_default"
    )]
    pub sender_payload_budget_bytes: u64,
    /// Planned raw send and receipt storage on this host. This excludes
    /// validation indexes, names, control events, and socket buffers.
    #[serde(
        default = "default_raw_event_budget_bytes",
        skip_serializing_if = "raw_event_budget_is_default"
    )]
    pub raw_event_budget_bytes: u64,
    /// Deep-merged over the shared harness base config for spawned servers.
    pub server_overlay: Value,
    /// Negative-control hook: pause senders once (scheduled-send latency).
    pub pause_sends: Option<SendPause>,
    /// Negative-control hook (latest/volatile cells): the designated peer
    /// `r0p0` joins on a clamped socket, does not read for this long, then
    /// resumes and drains. While paused, the server's bounded kernel handoff
    /// and outbound queue fill, so lossy-class pressure (supersession or
    /// eviction) engages deterministically.
    #[serde(with = "duration_micros_option")]
    pub pause_reads: Option<Duration>,
    /// Distinct coalescing keys one sender round-robins (`class: latest`
    /// only; `seq % latest_keys`). `1` is the newest-value cell — every send
    /// supersedes its still-undelivered predecessor. Keys equal to or
    /// exceeding the send count never coalesce and deliver everything.
    #[serde(default = "default_latest_keys")]
    pub latest_keys_per_sender: u32,
    /// Negative-control hook: stall every sender for this long from the first
    /// measured send, to trip the generator-lag bound deterministically.
    #[serde(with = "duration_micros_option")]
    pub stall_senders: Option<Duration>,
    /// Negative-control hook: recipient `r0p0` joins and then never reads
    /// again (slow-consumer eviction path).
    pub slow_reader: bool,
    /// Negative-control hook: SIGKILL the spawned server this long into the
    /// run (measured from the run epoch, warm-up included; must fall inside
    /// the scheduled sends, and the runner refuses otherwise).
    #[serde(with = "duration_micros_option")]
    pub kill_server_after: Option<Duration>,
    /// Run-scoped room-code prefix for this run so two concurrent runs
    /// against one shared external server start from distinct room
    /// namespaces (12 bits — a rare prefix collision degrades to loud join
    /// refusals, never silent cross-talk). Assigned by the runner from the
    /// run ID before any join; serialized for audit only.
    #[serde(default)]
    pub room_code_prefix: Option<String>,
    /// Negative-control hook: delay every rejoin by this long after the
    /// scheduled offline window, simulating a slow dial, upgrade, or join.
    #[serde(default, with = "duration_micros_option")]
    pub reconnect_delay: Option<Duration>,
    /// Negative-control hook: use the pre-#1352 five-second hard margin
    /// instead of the full reconnect budget.
    #[serde(default, skip_serializing_if = "legacy_reconnect_deadline_disabled")]
    pub legacy_reconnect_deadline: bool,
    /// Rooms whose peers connect and join at the same time during
    /// preparation (#2015). `1` keeps the one-room-at-a-time order.
    /// Preparation ends before the measurement epoch, so this changes only
    /// how long a large run takes to start.
    #[serde(
        default = "default_prepare_rooms",
        skip_serializing_if = "prepare_rooms_is_default"
    )]
    pub prepare_rooms: u32,
    /// Local addresses that peers bind before they connect, assigned
    /// round-robin by peer index (#2015). One source address gives one
    /// ephemeral-port range toward the endpoint (about 28,000 connections
    /// with the Linux default range); several addresses multiply it.
    /// Empty: the kernel picks the source address.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_addrs: Vec<std::net::IpAddr>,
    /// PEM file of the certificates that a `wss://` endpoint's chain must
    /// lead to (#2015). Peers and the metrics scrape trust only these.
    /// Required for a `wss://` endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ca_file: Option<PathBuf>,
}

pub(crate) fn default_planned_record_budget() -> u64 {
    32_000_000
}

pub(crate) fn default_sender_payload_budget_bytes() -> u64 {
    64 * 1024 * 1024
}

pub(crate) fn default_raw_event_budget_bytes() -> u64 {
    1024 * 1024 * 1024
}

fn raw_event_budget_is_default(value: &u64) -> bool {
    *value == default_raw_event_budget_bytes()
}

fn sender_payload_budget_is_default(value: &u64) -> bool {
    *value == default_sender_payload_budget_bytes()
}

fn planned_record_budget_is_default(value: &u64) -> bool {
    *value == default_planned_record_budget()
}

fn receipt_timings_disabled(enabled: &bool) -> bool {
    !enabled
}

fn legacy_reconnect_deadline_disabled(enabled: &bool) -> bool {
    !enabled
}

pub(crate) fn default_prepare_rooms() -> u32 {
    1
}

fn prepare_rooms_is_default(value: &u32) -> bool {
    *value == default_prepare_rooms()
}

fn parse_receipt_timings(raw: &str) -> Result<bool, String> {
    match raw {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err("CAPACITY_RUNNER_RECEIPT_TIMINGS must be 0, 1, false, or true".to_string()),
    }
}

/// Default coalescing-key count: one key per sender (the newest-value cell).
pub(crate) fn default_latest_keys() -> u32 {
    1
}

/// `Duration` as whole microseconds (u64) for artifact-stable serialization.
pub mod duration_micros {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        u64::try_from(value.as_micros())
            .unwrap_or(u64::MAX)
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        Ok(Duration::from_micros(u64::deserialize(deserializer)?))
    }
}

/// `Option<Duration>` as whole microseconds (u64), `None` serialized as null.
pub mod duration_micros_option {
    use serde::{Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(
        value: &Option<Duration>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(duration) => super::duration_micros::serialize(duration, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Duration>, D::Error> {
        use serde::Deserialize as _;
        let raw = Option::<u64>::deserialize(deserializer)?;
        Ok(raw.map(Duration::from_micros))
    }
}

/// Whole microseconds of `duration`, saturating at `u64::MAX`. The explicit
/// narrowing helper for every artifact timestamp and schedule offset (the
/// crate forbids silent `as` casts that can truncate).
pub fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Explicit widening of a collection count (usize -> u64).
pub fn count_u64(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// Explicit narrowing of a bounded wire quantity (u32 -> usize).
pub fn count_usize(value: u32) -> usize {
    usize::try_from(value).unwrap_or(0)
}

impl RunConfig {
    /// The runner's spawned-server posture: relay sessions, admission off,
    /// and the ceilings a capacity run must not trip. The connection caps
    /// stay coherent under the server's validation (a per-IP cap may not
    /// exceed the server-wide ceiling): both rise together so a many-client
    /// run — where every generator shares the server host's loopback address
    /// — never trips the per-IP budget. Room-creation budget rises for
    /// multi-room cells. Deep-merged over the shared harness base config by
    /// `spawn_server`.
    pub fn default_server_overlay() -> Value {
        serde_json::json!({
            "session": { "default_topology": "relay" },
            "rate_limit": { "max_room_creations": 1_000_000 },
            "security": {
                "max_connections": 1_000_000,
                "max_connections_per_ip": 1_000_000
            },
            "server": {
                "max_rooms": 1_000_000,
                "max_rooms_per_game": 1_000_000
            },
            "protocol": { "max_players_limit": 255 }
        })
    }

    /// The experiment cell's spawned-server posture: [`Self::default_server_overlay`]
    /// plus the opt-in `rkyv` game-data knob the opaque sender negotiates.
    /// The runner refuses an unsupported-format experiment whose overlay does
    /// not enable it, so the cell can never silently negotiate down to JSON.
    pub fn unsupported_format_overlay() -> Value {
        let mut overlay = Self::default_server_overlay();
        overlay["protocol"]["enable_rkyv_game_data"] = Value::Bool(true);
        overlay
    }

    /// The `v3-compact` cells' spawned-server posture (#2049):
    /// [`Self::default_server_overlay`] plus the compact game-data switch.
    /// The server turns the switch on by default, but the overlay sets it so
    /// that the manifest records it. The runner refuses a `v3-compact` run
    /// whose overlay does not enable it.
    pub fn compact_overlay() -> Value {
        let mut overlay = Self::default_server_overlay();
        overlay["protocol"]["enable_compact_game_data"] = Value::Bool(true);
        overlay
    }

    /// The compact posture with the game-data codecs on (#2058).
    pub fn codec_overlay() -> Value {
        let mut overlay = Self::compact_overlay();
        overlay["protocol"]["enable_game_data_codecs"] = Value::Bool(true);
        overlay
    }

    /// The spawned-server posture a run's encoding and experiment need.
    pub fn server_overlay_for(encoding: Encoding, experiment: Option<Experiment>) -> Value {
        match (experiment, encoding) {
            (Some(_), _) => Self::unsupported_format_overlay(),
            (None, Encoding::V3Compact) => Self::compact_overlay(),
            (None, Encoding::V2Json | Encoding::V3Json | Encoding::V3MessagePack) => {
                Self::default_server_overlay()
            }
        }
    }

    /// Six-character room code for one run's room (the server pins
    /// `room_code_length` to 6). The prefix is run-scoped, so concurrent
    /// runs against one shared external server start from distinct room
    /// namespaces (a rare prefix collision degrades to loud join refusals,
    /// never silent cross-talk). Rooms 0-999 carry three decimal digits;
    /// rooms from 1,000 to [`Self::MAX_ROOMS`] carry an uppercase letter and
    /// two base-36 digits (#2015).
    pub fn room_code(&self, room: u32) -> String {
        Self::room_code_for_generation(self.room_code_prefix.as_deref(), room, 0)
    }

    /// Six-character room code for one room's replacement generation.
    /// Generation 0 is the initial join's code (`room_code`); every
    /// replacement generation is `{prefix}{letter}{room in two base-36
    /// digits}`: the leading lowercase letter is a character class the
    /// decimal generation-0 suffixes never start with, so generation codes
    /// are disjoint from every initial code, and `(letter, room)` is
    /// injective for rooms below 36² (enforced: at most 999) — a replaced
    /// room rejoins a genuinely fresh room (the server creates it; the
    /// old, now-empty room tears down) instead of racing the old room's
    /// garbage collection.
    pub fn room_code_for_generation(prefix: Option<&str>, room: u32, generation: u32) -> String {
        let prefix = prefix.unwrap_or("FFF");
        if generation == 0 {
            if room < Self::DECIMAL_ROOMS {
                return format!("{prefix}{room:03}");
            }
            // A letter first keeps these codes disjoint from the decimal
            // ones. They overlap the replacement codes once the server
            // uppercases those, so room-replacement churn is limited to the
            // decimal rooms (`run_with_capture` refuses more).
            let index = room - Self::DECIMAL_ROOMS;
            let block = index / Self::BASE36_PAIRS;
            assert!(
                block < 26,
                "room {room} exceeds the {}-room code space",
                Self::MAX_ROOMS,
            );
            let letter = char::from_u32(u32::from(b'A') + block).expect("an uppercase letter");
            let pair = index % Self::BASE36_PAIRS;
            let high = char::from_digit(pair / 36, 36)
                .expect("a base-36 digit")
                .to_ascii_uppercase();
            let low = char::from_digit(pair % 36, 36)
                .expect("a base-36 digit")
                .to_ascii_uppercase();
            return format!("{prefix}{letter}{high}{low}");
        }
        assert!(
            generation <= Self::MAX_ROOM_GENERATION,
            "room generation {generation} exceeds the {}-generation code space",
            Self::MAX_ROOM_GENERATION,
        );
        let generation_letter =
            char::from_u32(u32::from(b'a') + generation - 1).expect("a lowercase letter");
        let high = char::from_digit(room / 36, 36).expect("the room fits two base-36 digits");
        let low = char::from_digit(room % 36, 36).expect("a base-36 digit");
        format!("{prefix}{generation_letter}{high}{low}")
    }

    /// Highest room-replacement generation the six-character code space
    /// holds: one code per lowercase letter (`a`..`z`), so a room can be
    /// replaced up to 26 times per run.
    pub(crate) const MAX_ROOM_GENERATION: u32 = 26;

    /// Rooms with a three-digit decimal code (0-999). Room-replacement churn
    /// is limited to these rooms.
    pub(crate) const DECIMAL_ROOMS: u32 = 1_000;

    /// Two base-36 digits.
    const BASE36_PAIRS: u32 = 36 * 36;

    /// Rooms one run holds: the decimal codes plus one letter and two
    /// base-36 digits per room above them (34,696).
    pub(crate) const MAX_ROOMS: u32 = Self::DECIMAL_ROOMS + 26 * Self::BASE36_PAIRS;

    /// Globally unique peer name: room-scoped sender keys are what make a
    /// cross-room delivery observable as a misroute.
    pub fn peer_name(room: u32, player: u32) -> String {
        format!("r{room}p{player}")
    }

    /// Message period for one sender, in microseconds (rounded down to at
    /// least 1). The rate is a float input, but the conversion goes through
    /// std's checked `Duration::from_secs_f64`, so no float-to-integer cast
    /// exists in the schedule's critical path.
    pub fn period_micros(&self) -> u64 {
        micros(Duration::from_secs_f64(1.0 / self.send_rate_per_sender)).max(1)
    }

    /// Scheduled sends per sender inside the warm-up window (floor).
    pub fn warmup_sends_per_sender(&self) -> u64 {
        micros(self.warmup) / self.period_micros()
    }

    /// Scheduled sends per sender inside the measured window (ceil).
    pub fn measured_sends_per_sender(&self) -> u64 {
        micros(self.duration).div_ceil(self.period_micros())
    }

    /// The send period of `player`'s sender, in microseconds: the run's
    /// period, in a payload-model run the mean period of the player's role
    /// (player 0 is the host), or in a corpus run the mean period of the
    /// player's track. A batch run (#2050) keeps the track's message period:
    /// each tick goes at its first message's slot.
    pub fn period_micros_for(&self, player: u32) -> u64 {
        if let Some(track) = self
            .payload_corpus
            .as_ref()
            .and_then(|corpus| corpus.track_of(player))
        {
            return track.period_us.max(1);
        }
        match self.payload_model {
            Some(model) => model.params().mean_period_us(player == 0),
            None => self.period_micros(),
        }
    }

    /// Whether senders send frames (a payload model or a corpus, #2058)
    /// instead of ledger payloads of one size.
    pub fn frame_payloads(&self) -> bool {
        self.payload_model.is_some() || self.payload_corpus.is_some()
    }

    /// Warm-up message slots of `player`'s sender (floor): one send per
    /// slot, or in a batch run one per tick that starts in a slot.
    pub fn warmup_slots_for(&self, player: u32) -> u64 {
        micros(self.warmup) / self.period_micros_for(player)
    }

    /// Measured message slots of `player`'s sender (ceil).
    pub fn measured_slots_for(&self, player: u32) -> u64 {
        micros(self.duration).div_ceil(self.period_micros_for(player))
    }

    /// The ticks of `player`'s track in a batch run (#2050), and the
    /// track's messages.
    pub fn ticks_for(&self, player: u32) -> Option<(&crate::corpus::TickSpec, u64)> {
        let track = self.payload_corpus.as_ref()?.track_of(player)?;
        Some((track.ticks.as_ref()?, track.frames))
    }

    /// Scheduled warm-up sends of `player`'s sender.
    pub fn warmup_sends_for(&self, player: u32) -> u64 {
        let slots = self.warmup_slots_for(player);
        self.ticks_for(player)
            .map_or(slots, |(ticks, frames)| ticks.sends_below(frames, slots))
    }

    /// Scheduled measured sends of `player`'s sender.
    pub fn measured_sends_for(&self, player: u32) -> u64 {
        let measured = self.measured_slots_for(player);
        self.ticks_for(player).map_or(measured, |(ticks, frames)| {
            let warmup = self.warmup_slots_for(player);
            ticks
                .sends_below(frames, warmup.saturating_add(measured))
                .saturating_sub(ticks.sends_below(frames, warmup))
        })
    }

    /// Whether senders send ledger payloads: `payload_bytes` long, at
    /// `send_rate_per_sender`. A payload-model run (#2058) sends model frames
    /// at the rate of each role, and a corpus run (#2058) replays each track
    /// at its own rate; both ignore the two settings.
    pub fn uses_ledger_payloads(&self) -> bool {
        !self.frame_payloads()
    }

    /// Whether the run uses the #2058 additions (a payload model or a codec
    /// arm), which write artifact schema 16 (17 with room-spool capture).
    pub fn uses_game_payloads(&self) -> bool {
        self.frame_payloads() || self.game_data_codec.is_some()
    }

    /// How the oracle checks each event's payload: sizes by the configured
    /// size, or in a payload-model or corpus run by each delivery's own
    /// send; and in a codec run (#2058) the payload digests.
    pub fn payload_rule(&self) -> crate::oracle::PayloadRule {
        let size = if self.frame_payloads() {
            crate::oracle::PayloadSizeRule::AsSent
        } else {
            crate::oracle::PayloadSizeRule::Exact(self.payload_bytes)
        };
        crate::oracle::PayloadRule {
            size,
            digests: self.game_data_codec.is_some(),
        }
    }

    pub fn validate_sender_payload_budget(&self) -> Result<u64, String> {
        let bytes = match (&self.payload_corpus, self.payload_model) {
            // A corpus run holds the tracks once, and each sender holds its
            // current frame.
            (Some(corpus), _) => corpus
                .room_payload_bytes(self.players_per_room)
                .and_then(|room| room.checked_mul(u64::from(self.rooms)))
                .and_then(|senders| senders.checked_add(corpus.total_bytes()?)),
            // A model sender holds its model state and its current frame.
            (None, Some(model)) => model
                .params()
                .room_payload_bytes(self.players_per_room)
                .and_then(|room| room.checked_mul(u64::from(self.rooms))),
            (None, None) => u64::from(self.rooms)
                .checked_mul(u64::from(self.players_per_room))
                .and_then(|senders| senders.checked_mul(u64::from(self.payload_bytes))),
        }
        .and_then(|bytes| bytes.checked_add(self.stream_codec_bytes()?))
        .ok_or_else(|| "sender payload byte count overflows".to_string())?;
        if self.sender_payload_budget_bytes == 0 || bytes > self.sender_payload_budget_bytes {
            return Err(format!(
                "one payload per sender (and any zstd_stream codec state) needs {bytes} bytes; sender_payload_budget_bytes is {}. Reduce the workload or explicitly set CAPACITY_RUNNER_SENDER_PAYLOAD_BUDGET_BYTES for a provisioned host",
                self.sender_payload_budget_bytes
            ));
        }
        Ok(bytes)
    }

    /// The `zstd_stream` state of a codec run (#2058): an encoder per sender,
    /// and at each recipient a decoder per other sender. 0 in other runs.
    fn stream_codec_bytes(&self) -> Option<u64> {
        if self.game_data_codec != Some(CodecArm::ZstdStream) {
            return Some(0);
        }
        let players = u64::from(self.players_per_room);
        let per_room = players
            .checked_mul(crate::codec::STREAM_ENCODER_BYTES)?
            .checked_add(
                players
                    .checked_mul(players.saturating_sub(1))?
                    .checked_mul(crate::codec::STREAM_DECODER_BYTES)?,
            )?;
        per_room.checked_mul(u64::from(self.rooms))
    }

    pub fn validate_planned_record_budget(&self) -> Result<u64, String> {
        if let Some(corpus) = &self.payload_corpus {
            corpus.validate()?;
        }
        if self.uses_ledger_payloads() {
            if !self.send_rate_per_sender.is_finite() || self.send_rate_per_sender <= 0.0 {
                return Err("send rate must be finite and positive".to_string());
            }
            Duration::try_from_secs_f64(1.0 / self.send_rate_per_sender)
                .map_err(|_| "send period exceeds the run clock".to_string())?;
        }
        if self.warmup.as_micros() > u128::from(u64::MAX)
            || self.duration.as_micros() > u128::from(u64::MAX)
        {
            return Err("schedule duration exceeds the run clock".to_string());
        }
        // Each send is one send record and a receipt at every other member:
        // players_per_room records per send. A payload-model or corpus run
        // gives each role or track its own period, so the room's sends are
        // a sum over the schedule groups.
        let room_sends = self
            .schedule_groups()
            .into_iter()
            .try_fold(0_u64, |total, (player, count)| {
                self.warmup_sends_for(player)
                    .checked_add(self.measured_sends_for(player))
                    .and_then(|sends| sends.checked_mul(count))
                    .and_then(|sends| total.checked_add(sends))
            })
            .ok_or_else(|| "planned record count overflows".to_string())?;
        let planned = room_sends
            .checked_mul(u64::from(self.rooms))
            .and_then(|sends| sends.checked_mul(u64::from(self.players_per_room)))
            .ok_or_else(|| "planned record count overflows".to_string())?;
        if self.planned_record_budget == 0 || planned > self.planned_record_budget {
            return Err(format!(
                "planned workload needs {planned} send and delivery records; planned_record_budget is {}. Reduce the workload or explicitly set CAPACITY_RUNNER_PLANNED_RECORD_BUDGET for a provisioned host",
                self.planned_record_budget
            ));
        }
        Ok(planned)
    }

    /// The players of one room grouped by send schedule: a representative
    /// player and the number of players with its period
    /// ([`period_micros_for`](Self::period_micros_for)). The number of
    /// groups follows the corpus tracks or the model roles, not
    /// `players_per_room`, so admission stays cheap for any player count.
    fn schedule_groups(&self) -> Vec<(u32, u64)> {
        let players = u64::from(self.players_per_room);
        if let Some(corpus) = self
            .payload_corpus
            .as_ref()
            .filter(|corpus| !corpus.tracks.is_empty())
        {
            // Player p replays track p % tracks.
            let tracks = count_u64(corpus.tracks.len());
            return (0..corpus.tracks.len())
                .filter_map(|track| {
                    let player = u32::try_from(track).ok()?;
                    let count = players / tracks + u64::from(u64::from(player) < players % tracks);
                    (count > 0).then_some((player, count))
                })
                .collect();
        }
        if self.payload_model.is_some() {
            // The host (player 0) has its own period.
            return [(0, players.min(1)), (1, players.saturating_sub(1))]
                .into_iter()
                .filter(|&(_, count)| count > 0)
                .collect();
        }
        if players == 0 {
            Vec::new()
        } else {
            vec![(0, players)]
        }
    }

    /// Keep the full schedule limit and charge resident event storage for one room.
    pub(super) fn validate_partitioned_room_budget(&self) -> Result<u64, String> {
        if !(1..=999).contains(&self.rooms) {
            return Err("partitioned collection requires 1 to 999 rooms".into());
        }
        self.validate_planned_record_budget()?;
        let mut room = self.clone();
        room.rooms = 1;
        room.validate_raw_event_budget()
    }

    /// Check planned raw rows against the host byte budget before allocation.
    pub fn validate_raw_event_budget(&self) -> Result<u64, String> {
        let records = self.validate_planned_record_budget()?;
        let sends = records
            .checked_div(u64::from(self.players_per_room))
            .ok_or_else(|| "raw event storage requires at least one player".to_string())?;
        let bytes = sends
            .checked_mul(count_u64(std::mem::size_of::<crate::records::SentEvent>()))
            .and_then(|send_bytes| {
                (records - sends)
                    .checked_mul(count_u64(
                        std::mem::size_of::<crate::records::ReceiptEvent>(),
                    ))
                    .and_then(|receipt_bytes| send_bytes.checked_add(receipt_bytes))
            })
            .ok_or_else(|| "planned raw event byte count overflows".to_string())?;
        if self.raw_event_budget_bytes == 0 || bytes > self.raw_event_budget_bytes {
            return Err(format!(
                "planned raw send and receipt storage needs {bytes} bytes; raw_event_budget_bytes is {}. Reduce the workload or explicitly set CAPACITY_RUNNER_RAW_EVENT_BUDGET_BYTES for a provisioned host; indexes and other process memory need separate headroom",
                self.raw_event_budget_bytes
            ));
        }
        Ok(bytes)
    }

    /// Build the run config from `CAPACITY_RUNNER_*` environment
    /// variables so the runner is standalone on a capacity host:
    ///
    /// `ENDPOINT` (optional), `EXTERNAL_HOST_EVIDENCE` (optional JSON file,
    /// embedded before the run; requires `ENDPOINT`), `SEED`, `ROOMS`, `PLAYERS`, `ENCODING`
    /// (`v2-json` | `v3-json` | `v3-msgpack` | `v3-compact`; a `v3-compact`
    /// run needs a server with `protocol.enable_compact_game_data` on, which
    /// the spawned server gets from [`Self::compact_overlay`] and an external
    /// one by default or from `SIGNAL_FISH__PROTOCOL__ENABLE_COMPACT_GAME_DATA=true`),
    /// `PAYLOAD_BYTES`, `PAYLOAD_SHAPE` (`padding` |
    /// `float-heavy`), `PAYLOAD_MODEL` (`static` | `browser` | `active`: the
    /// game-like payload model of #2058, see `game_model.rs`; it needs
    /// `v3-compact` and jittered sends, sends each role at its model rate,
    /// and replaces `PAYLOAD_BYTES`, `PAYLOAD_SHAPE` and `RATE_PER_SENDER`),
    /// `PAYLOAD_CORPUS` (the path of a local capture to replay instead, see
    /// `corpus.rs`; the same needs and replacements as `PAYLOAD_MODEL`) with
    /// `PAYLOAD_CORPUS_EXCLUDE_TAGS` (comma-separated tags to skip),
    /// `CODEC` (`none` | `zstd` | `zstd_stream`: the game-data codec arm of
    /// #2058 on `v3-compact`; `zstd_stream` needs class `reliable` and churn
    /// `none`; a spawned server gets [`Self::codec_overlay`], an external
    /// one needs `SIGNAL_FISH__PROTOCOL__ENABLE_GAME_DATA_CODECS=true`),
    /// `BATCH` (`none` | `ticks`: the batch arm of #2050; it needs a codec
    /// arm and `PAYLOAD_CORPUS`, and sends each tick of a track as one
    /// batch frame),
    /// `RATE_PER_SENDER`, `SEND_ALIGNMENT` (`jittered` |
    /// `tick-aligned` | `tick-spread`), `CLASS`
    /// (`reliable` | `latest` | `volatile`), `EXPERIMENT`
    /// (`unsupported-format`), `LATEST_KEYS`, `WARMUP_SECS`,
    /// `DURATION_SECS`, `CHURN` (`none` | `reconnect-burst` |
    /// `room-replacement`) with `CHURN_FRACTION_PERCENT`,
    /// `CHURN_START_MS`, `CHURN_WINDOW_MS`, `CHURN_INTERVAL_MS`,
    /// `OUTPUT_DIR`, `LAG_BOUND_MS`, `SAMPLE_INTERVAL_MS`, `PLANNED_RECORD_BUDGET`,
    /// `SENDER_PAYLOAD_BUDGET_BYTES`, `RAW_EVENT_BUDGET_BYTES`, `PREPARE_ROOMS`,
    /// `SOURCE_ADDRS` (comma-separated IPs), `TLS_CA_FILE` (PEM; required
    /// for a `wss://` endpoint). Absent optional
    /// variables fall back to the small default scenario; required scalars
    /// fall back to the same defaults so a bare invocation just works. Each
    /// run needs a FRESH `OUTPUT_DIR` (a directory that already holds a run
    /// manifest is refused).
    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| -> Result<Option<String>, String> {
            match std::env::var(format!("CAPACITY_RUNNER_{name}")) {
                Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
                Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
                Err(error) => Err(format!("CAPACITY_RUNNER_{name}: {error}")),
            }
        };
        let endpoint = var("ENDPOINT")?;
        let external_host_evidence = var("EXTERNAL_HOST_EVIDENCE")?
            .map(|path| {
                let bytes = std::fs::read(&path)
                    .map_err(|error| format!("read external host evidence {path}: {error}"))?;
                serde_json::from_slice::<ExternalHostEvidence>(&bytes)
                    .map_err(|error| format!("parse external host evidence {path}: {error}"))
            })
            .transpose()?;
        let seed = var("SEED")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_SEED: {error}"))?;
        let rooms = var("ROOMS")?
            .map(|raw| raw.parse::<u32>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_ROOMS: {error}"))?;
        let players = var("PLAYERS")?
            .map(|raw| raw.parse::<u32>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_PLAYERS: {error}"))?;
        let payload = var("PAYLOAD_BYTES")?
            .map(|raw| raw.parse::<u32>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_PAYLOAD_BYTES: {error}"))?;
        let rate = var("RATE_PER_SENDER")?
            .map(|raw| raw.parse::<f64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_RATE_PER_SENDER: {error}"))?;
        let encoding = match var("ENCODING")? {
            Some(raw) => Some(Encoding::parse(&raw)?),
            None => None,
        };
        let payload_shape = match var("PAYLOAD_SHAPE")? {
            Some(raw) => PayloadShape::parse(&raw)?,
            None => PayloadShape::default(),
        };
        let payload_model = var("PAYLOAD_MODEL")?
            .map(|raw| {
                crate::game_model::ModelPreset::parse(raw.trim()).ok_or_else(|| {
                    format!(
                        "CAPACITY_RUNNER_PAYLOAD_MODEL: unsupported payload model {raw:?} \
                         (expected \"static\", \"browser\" or \"active\")"
                    )
                })
            })
            .transpose()?;
        let game_data_batch = match var("BATCH")? {
            Some(raw) => BatchArm::parse(raw.trim())?,
            None => None,
        };
        let payload_corpus = match var("PAYLOAD_CORPUS")? {
            Some(raw) => {
                let exclude_tags: Vec<String> = var("PAYLOAD_CORPUS_EXCLUDE_TAGS")?
                    .map(|tags| {
                        tags.split(',')
                            .map(str::trim)
                            .filter(|tag| !tag.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let tick_gap_us = game_data_batch.map(|BatchArm::Ticks| crate::corpus::TICK_GAP_US);
                let corpus = crate::corpus::load(Path::new(raw.trim()), &exclude_tags, tick_gap_us)
                    .map_err(|error| format!("CAPACITY_RUNNER_PAYLOAD_CORPUS: {error}"))?;
                Some(corpus.spec)
            }
            None => None,
        };
        let game_data_codec = match var("CODEC")? {
            Some(raw) => CodecArm::parse(raw.trim())?,
            None => None,
        };
        let send_alignment = match var("SEND_ALIGNMENT")? {
            Some(raw) => SendAlignment::parse(&raw)?,
            None => SendAlignment::default(),
        };
        let delivery_class = match var("CLASS")? {
            Some(raw) => Some(DeliveryClass::parse(&raw)?),
            None => None,
        };
        let experiment = match var("EXPERIMENT")? {
            Some(raw) => Some(Experiment::parse(&raw)?),
            None => None,
        };
        let encoding = encoding.unwrap_or(Encoding::V3Json);
        let churn_fraction = var("CHURN_FRACTION_PERCENT")?
            .map(|raw| raw.parse::<u32>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_CHURN_FRACTION_PERCENT: {error}"))?;
        let churn_start_ms = var("CHURN_START_MS")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_CHURN_START_MS: {error}"))?;
        let churn_window_ms = var("CHURN_WINDOW_MS")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_CHURN_WINDOW_MS: {error}"))?;
        let churn_interval_ms = var("CHURN_INTERVAL_MS")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_CHURN_INTERVAL_MS: {error}"))?;
        let churn = match var("CHURN")? {
            Some(raw) => {
                let parsed = ChurnSchedule::parse(&raw)?;
                // Each shape's defaults live in its one constructor; the
                // env overrides substitute per field, so the bare
                // `CHURN=<kind>` config and the fully-shaped one cannot
                // drift apart.
                match parsed {
                    ChurnSchedule::None => ChurnSchedule::None,
                    ChurnSchedule::ReconnectBurst { .. } => {
                        let ChurnSchedule::ReconnectBurst {
                            fraction_percent,
                            start,
                            window,
                        } = ChurnSchedule::reconnect_burst_default()
                        else {
                            unreachable!("the default shape is a burst");
                        };
                        ChurnSchedule::ReconnectBurst {
                            fraction_percent: churn_fraction.unwrap_or(fraction_percent),
                            start: churn_start_ms.map(Duration::from_millis).unwrap_or(start),
                            window: churn_window_ms.map(Duration::from_millis).unwrap_or(window),
                        }
                    }
                    ChurnSchedule::RoomReplacement { .. } => {
                        let ChurnSchedule::RoomReplacement {
                            fraction_percent,
                            start,
                            window,
                            interval,
                        } = ChurnSchedule::room_replacement_default()
                        else {
                            unreachable!("the default shape is a room replacement");
                        };
                        ChurnSchedule::RoomReplacement {
                            fraction_percent: churn_fraction.unwrap_or(fraction_percent),
                            start: churn_start_ms.map(Duration::from_millis).unwrap_or(start),
                            window: churn_window_ms.map(Duration::from_millis).unwrap_or(window),
                            interval: churn_interval_ms
                                .map(Duration::from_millis)
                                .unwrap_or(interval),
                        }
                    }
                }
            }
            None => ChurnSchedule::None,
        };
        let warmup_secs = var("WARMUP_SECS")?
            .map(|raw| raw.parse::<f64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_WARMUP_SECS: {error}"))?;
        let latest_keys = var("LATEST_KEYS")?
            .map(|raw| raw.parse::<u32>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_LATEST_KEYS: {error}"))?;
        let duration_secs = var("DURATION_SECS")?
            .map(|raw| raw.parse::<f64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_DURATION_SECS: {error}"))?;
        let output_dir = var("OUTPUT_DIR")?;
        let lag_bound_ms = var("LAG_BOUND_MS")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_LAG_BOUND_MS: {error}"))?;
        let sample_ms = var("SAMPLE_INTERVAL_MS")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_SAMPLE_INTERVAL_MS: {error}"))?;

        let receipt_timings = var("RECEIPT_TIMINGS")?
            .map(|raw| parse_receipt_timings(&raw))
            .transpose()?
            .unwrap_or(false);
        let planned_record_budget = var("PLANNED_RECORD_BUDGET")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_PLANNED_RECORD_BUDGET: {error}"))?
            .unwrap_or_else(default_planned_record_budget);
        let sender_payload_budget_bytes = var("SENDER_PAYLOAD_BUDGET_BYTES")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_SENDER_PAYLOAD_BUDGET_BYTES: {error}"))?
            .unwrap_or_else(default_sender_payload_budget_bytes);
        let raw_event_budget_bytes = var("RAW_EVENT_BUDGET_BYTES")?
            .map(|raw| raw.parse::<u64>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_RAW_EVENT_BUDGET_BYTES: {error}"))?
            .unwrap_or_else(default_raw_event_budget_bytes);
        let prepare_rooms = var("PREPARE_ROOMS")?
            .map(|raw| raw.parse::<u32>())
            .transpose()
            .map_err(|error| format!("CAPACITY_RUNNER_PREPARE_ROOMS: {error}"))?
            .unwrap_or_else(default_prepare_rooms);
        let source_addrs = var("SOURCE_ADDRS")?
            .map(|raw| parse_source_addrs(&raw))
            .transpose()?
            .unwrap_or_default();
        let tls_ca_file = var("TLS_CA_FILE")?.map(PathBuf::from);
        Ok(RunConfig {
            endpoint,
            external_host_evidence,
            seed: seed.unwrap_or(0xC0FFEE),
            rooms: rooms.unwrap_or(1),
            players_per_room: players.unwrap_or(4),
            encoding,
            payload_bytes: payload.unwrap_or(96),
            payload_shape,
            payload_model,
            payload_corpus,
            game_data_codec,
            game_data_batch,
            send_rate_per_sender: rate.unwrap_or(20.0),
            send_alignment,
            delivery_class: delivery_class.unwrap_or(DeliveryClass::Reliable),
            experiment,
            warmup: Duration::from_secs_f64(warmup_secs.unwrap_or(0.2)),
            duration: Duration::from_secs_f64(duration_secs.unwrap_or(1.2)),
            churn,
            output_dir: output_dir
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("signal-fish-capacity-run")),
            generator_lag_bound: Duration::from_millis(lag_bound_ms.unwrap_or(250)),
            drain_grace: Duration::from_secs(2),
            sample_interval: Duration::from_millis(sample_ms.unwrap_or(250)),
            receipt_timings,
            planned_record_budget,
            sender_payload_budget_bytes,
            raw_event_budget_bytes,
            server_overlay: match (game_data_codec, experiment, encoding) {
                (Some(_), None, Encoding::V3Compact) => Self::codec_overlay(),
                _ => Self::server_overlay_for(encoding, experiment),
            },
            pause_sends: None,
            pause_reads: None,
            latest_keys_per_sender: latest_keys.unwrap_or_else(default_latest_keys),
            stall_senders: None,
            slow_reader: false,
            kill_server_after: None,
            room_code_prefix: None,
            reconnect_delay: None,
            legacy_reconnect_deadline: false,
            prepare_rooms,
            source_addrs,
            tls_ca_file,
        })
    }
}

/// Comma-separated IP addresses for `CAPACITY_RUNNER_SOURCE_ADDRS`.
fn parse_source_addrs(raw: &str) -> Result<Vec<std::net::IpAddr>, String> {
    raw.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            part.parse::<std::net::IpAddr>()
                .map_err(|error| format!("CAPACITY_RUNNER_SOURCE_ADDRS: {part}: {error}"))
        })
        .collect()
}

#[cfg(test)]
mod receipt_timing_tests {
    use super::*;

    #[test]
    /// Byte admission must match independent schedules at the exact limit.
    fn raw_event_budget_matches_planned_vector_storage_and_exact_boundaries() {
        for (rooms, players, seconds) in [(1, 2, 2), (2, 4, 3), (1, 16, 600)] {
            let mut config = crate::scenario_config(Encoding::V3Json);
            config.rooms = rooms;
            config.players_per_room = players;
            config.send_rate_per_sender = 60.0;
            config.warmup = Duration::from_secs(120);
            config.duration = Duration::from_secs(seconds);
            let (plans, _) = crate::schedule::build_run_shape(&config).unwrap();
            let sends: usize = plans.iter().map(|plan| plan.sends.len()).sum();
            let expected = count_u64(
                sends * std::mem::size_of::<crate::records::SentEvent>()
                    + sends
                        * (players as usize - 1)
                        * std::mem::size_of::<crate::records::ReceiptEvent>(),
            );
            for budget in [0, expected - 1, expected, expected + 1] {
                config.raw_event_budget_bytes = budget;
                let actual = config.validate_raw_event_budget();
                if budget >= expected {
                    assert_eq!(actual.unwrap(), expected);
                } else {
                    assert!(actual.unwrap_err().contains(&expected.to_string()));
                }
            }
            assert!(expected <= default_raw_event_budget_bytes());
        }
    }

    #[test]
    /// An admitted row count must still fit the byte budget without overflow.
    fn raw_event_budget_rejects_large_admitted_counts_and_overflow() {
        let mut config = crate::scenario_config(Encoding::V3Json);
        config.players_per_room = 16;
        config.rooms = 2;
        config.send_rate_per_sender = 60.0;
        config.warmup = Duration::from_secs(120);
        config.duration = Duration::from_secs(600);
        assert!(config.validate_planned_record_budget().is_ok());
        assert!(config
            .validate_raw_event_budget()
            .unwrap_err()
            .contains("RAW_EVENT_BUDGET_BYTES"));
        config.raw_event_budget_bytes = u64::MAX;
        assert!(config.validate_raw_event_budget().is_ok());
        config.planned_record_budget = u64::MAX;
        config.rooms = 1;
        config.players_per_room = 1;
        config.send_rate_per_sender = 1_000_000.0;
        config.warmup = Duration::ZERO;
        config.duration = Duration::from_micros(u64::MAX / 2);
        assert_eq!(
            config.validate_raw_event_budget().unwrap_err(),
            "planned raw event byte count overflows"
        );
        config.players_per_room = 0;
        assert!(config.validate_raw_event_budget().is_err());
    }

    #[test]
    fn sender_payload_budget_counts_all_senders_and_checks_exact_boundaries() {
        let mut config = crate::scenario_config(Encoding::V3Json);
        for (rooms, players, payload) in [(1, 4, 96), (999, 16, 96), (2, 8, u32::MAX)] {
            config.rooms = rooms;
            config.players_per_room = players;
            config.payload_bytes = payload;
            let expected = u64::from(rooms) * u64::from(players) * u64::from(payload);
            for budget in [0, expected - 1, expected, expected + 1] {
                config.sender_payload_budget_bytes = budget;
                let result = config.validate_sender_payload_budget();
                if budget >= expected {
                    assert_eq!(result.expect("explicitly admitted payload"), expected);
                } else {
                    assert!(result
                        .expect_err("payload refused")
                        .contains(&expected.to_string()));
                }
            }
        }
        config.rooms = u32::MAX;
        config.players_per_room = u32::MAX;
        config.payload_bytes = u32::MAX;
        config.sender_payload_budget_bytes = u64::MAX;
        assert_eq!(
            config.validate_sender_payload_budget().unwrap_err(),
            "sender payload byte count overflows"
        );
    }

    #[test]
    fn default_sender_payload_budget_preserves_campaign_and_refuses_large_frames() {
        let mut config = crate::scenario_config(Encoding::V3Json);
        config.rooms = 999;
        config.players_per_room = 16;
        assert_eq!(
            config
                .validate_sender_payload_budget()
                .expect("campaign payload fits"),
            1_534_464
        );
        config.rooms = 1;
        config.players_per_room = 4;
        config.payload_bytes = 16 * 1024 * 1024;
        assert_eq!(
            config
                .validate_sender_payload_budget()
                .expect("exact default bound"),
            67_108_864
        );
        config.payload_bytes += 1;
        assert!(config.validate_sender_payload_budget().is_err());
        config.sender_payload_budget_bytes += 4;
        assert_eq!(
            config
                .validate_sender_payload_budget()
                .expect("explicit host override"),
            67_108_868
        );
    }

    #[test]
    fn planned_record_budget_matches_the_full_offered_work_and_boundaries() {
        for (rooms, players, rate, warmup, duration) in [
            (1, 2, 10.0, 0, 1),
            (3, 4, 20.0, 1, 2),
            (1, 16, 60.0, 120, 600),
        ] {
            let mut config = crate::scenario_config(Encoding::V3Json);
            config.rooms = rooms;
            config.players_per_room = players;
            config.send_rate_per_sender = rate;
            config.warmup = Duration::from_secs(warmup);
            config.duration = Duration::from_secs(duration);
            let (plans, _) = crate::schedule::build_run_shape(&config).expect("schedule");
            let sends: u64 = plans.iter().map(|plan| count_u64(plan.sends.len())).sum();
            let expected = sends + sends * u64::from(players - 1);
            if players == 16 {
                assert_eq!(expected, 11_059_712, "original long workload is unchanged");
            }
            for budget in [0, expected - 1, expected, expected + 1] {
                config.planned_record_budget = budget;
                let result = config.validate_planned_record_budget();
                if budget >= expected {
                    assert_eq!(result.expect("admitted workload"), expected);
                } else {
                    assert!(result
                        .expect_err("refused workload")
                        .contains(&expected.to_string()));
                }
            }
        }
    }

    #[test]
    fn planned_record_budget_rejects_overflow_and_invalid_clocks_without_allocating() {
        let mut config = crate::scenario_config(Encoding::V3Json);
        config.planned_record_budget = u64::MAX;
        config.rooms = 999;
        config.players_per_room = u32::MAX;
        config.duration = Duration::from_micros(u64::MAX);
        config.warmup = Duration::ZERO;
        config.send_rate_per_sender = 1_000_000.0;
        assert_eq!(
            config.validate_planned_record_budget().unwrap_err(),
            "planned record count overflows"
        );
        for rate in [f64::NAN, f64::INFINITY, -1.0, 0.0, f64::MIN_POSITIVE] {
            config.send_rate_per_sender = rate;
            assert!(
                config.validate_planned_record_budget().is_err(),
                "rate {rate}"
            );
        }
        config.send_rate_per_sender = 20.0;
        config.duration = Duration::MAX;
        assert!(config.validate_planned_record_budget().is_err());
    }

    #[test]
    /// #1925: both workload settings accept their two names, refuse others,
    /// and default to the old shape when a config JSON omits them.
    fn alignment_and_payload_shape_parse_and_default_to_the_old_shape() {
        assert_eq!(
            SendAlignment::parse("jittered"),
            Ok(SendAlignment::Jittered)
        );
        assert_eq!(
            SendAlignment::parse("tick-aligned"),
            Ok(SendAlignment::TickAligned)
        );
        assert_eq!(
            SendAlignment::parse("tick-spread"),
            Ok(SendAlignment::TickSpread)
        );
        assert!(!SendAlignment::Jittered.is_tick());
        assert!(SendAlignment::TickAligned.is_tick());
        assert!(SendAlignment::TickSpread.is_tick());
        assert_eq!(PayloadShape::parse("padding"), Ok(PayloadShape::Padding));
        assert_eq!(
            PayloadShape::parse("float-heavy"),
            Ok(PayloadShape::FloatHeavy)
        );
        for raw in [
            "",
            "tick_aligned",
            "TickAligned",
            "tick_spread",
            "TickSpread",
        ] {
            assert!(SendAlignment::parse(raw)
                .unwrap_err()
                .contains("\"tick-spread\""));
        }
        for raw in ["", "float_heavy", "FloatHeavy"] {
            assert!(PayloadShape::parse(raw)
                .unwrap_err()
                .contains("\"float-heavy\""));
        }
        let mut value = serde_json::to_value(crate::scenario_config(Encoding::V3Json)).unwrap();
        let fields = value.as_object_mut().unwrap();
        assert_eq!(fields.remove("send_alignment"), Some("Jittered".into()));
        assert_eq!(fields.remove("payload_shape"), Some("Padding".into()));
        let restored: RunConfig = serde_json::from_value(value).unwrap();
        assert_eq!(restored.send_alignment, SendAlignment::Jittered);
        assert_eq!(restored.payload_shape, PayloadShape::Padding);
    }

    #[test]
    /// Default options must preserve old manifest bytes and explicit overrides.
    fn receipt_timing_option_is_explicit_and_old_config_bytes_round_trip() {
        for (raw, expected) in [("0", false), ("false", false), ("1", true), ("true", true)] {
            assert_eq!(parse_receipt_timings(raw).expect("valid option"), expected);
        }
        for raw in ["", "yes", "2"] {
            assert!(parse_receipt_timings(raw).is_err());
        }
        let mut config = crate::scenario_config(Encoding::V3Json);
        let old_bytes = serde_json::to_vec(&config).expect("default config");
        let value: serde_json::Value = serde_json::from_slice(&old_bytes).expect("config JSON");
        assert!(value.get("receipt_timings").is_none());
        assert!(value.get("planned_record_budget").is_none());
        assert!(value.get("sender_payload_budget_bytes").is_none());
        assert!(value.get("raw_event_budget_bytes").is_none());
        let restored: RunConfig = serde_json::from_slice(&old_bytes).expect("old config shape");
        assert!(!restored.receipt_timings);
        assert_eq!(
            serde_json::to_vec(&restored).expect("restored config"),
            old_bytes
        );
        config.planned_record_budget = 1234;
        config.sender_payload_budget_bytes = 5678;
        config.raw_event_budget_bytes = 9012;
        let custom = serde_json::to_vec(&config).expect("custom budget");
        let restored: RunConfig = serde_json::from_slice(&custom).expect("custom config");
        assert_eq!(restored.planned_record_budget, 1234);
        assert_eq!(restored.sender_payload_budget_bytes, 5678);
        assert_eq!(restored.raw_event_budget_bytes, 9012);
        config.receipt_timings = true;
        assert_eq!(
            serde_json::to_value(config).expect("enabled config")["receipt_timings"],
            true
        );
    }
}

#[cfg(test)]
mod schedule_group_tests {
    use super::*;

    fn per_player_sends(config: &RunConfig) -> u64 {
        (0..config.players_per_room)
            .map(|player| config.warmup_sends_for(player) + config.measured_sends_for(player))
            .sum()
    }

    fn grouped_sends(config: &RunConfig) -> u64 {
        config
            .schedule_groups()
            .into_iter()
            .map(|(player, count)| {
                (config.warmup_sends_for(player) + config.measured_sends_for(player)) * count
            })
            .sum()
    }

    /// The schedule groups count every player once with its own period, for
    /// ledger, payload-model and corpus runs, and admission of
    /// `u32::MAX` players no longer walks every player.
    #[test]
    fn schedule_groups_sum_each_players_sends() {
        let mut ledger = crate::scenario_config(Encoding::V3Json);
        ledger.warmup = Duration::from_secs(3);
        ledger.duration = Duration::from_secs(7);
        let mut model = ledger.clone();
        model.payload_model = Some(crate::game_model::ModelPreset::Active);
        let mut corpus = ledger.clone();
        corpus.payload_corpus = Some(crate::corpus::CorpusSpec {
            path: "corpus.jsonl".into(),
            sha256: String::new(),
            exclude_tags: Vec::new(),
            untagged_messages: 0,
            tick_gap_us: None,
            tracks: [16_667, 50_000, 100_000]
                .into_iter()
                .map(|period_us| crate::corpus::TrackSpec {
                    frames: 1,
                    bytes: 1,
                    max_frame_bytes: 1,
                    period_us,
                    ticks: None,
                })
                .collect(),
        });
        for config in [&mut ledger, &mut model, &mut corpus] {
            for players in 0..=7 {
                config.players_per_room = players;
                assert_eq!(
                    grouped_sends(config),
                    per_player_sends(config),
                    "{players} players"
                );
                let groups = config.schedule_groups();
                assert_eq!(
                    groups.iter().map(|&(_, count)| count).sum::<u64>(),
                    u64::from(players)
                );
            }
            config.players_per_room = u32::MAX;
            assert!(config.schedule_groups().len() <= 3);
        }
    }
}

#[cfg(test)]
mod room_code_tests {
    use super::*;

    /// #2015: one run holds 34,696 rooms with distinct six-character codes,
    /// and rooms below 1,000 keep their decimal codes.
    #[test]
    fn room_codes_are_distinct_across_the_whole_code_space() {
        let mut seen = std::collections::HashSet::new();
        for room in 0..RunConfig::MAX_ROOMS {
            let code = RunConfig::room_code_for_generation(Some("ABC"), room, 0);
            assert_eq!(code.len(), 6, "room {room}: {code}");
            assert!(
                code.bytes()
                    .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase()),
                "room {room}: {code} must already be in the server's uppercase form"
            );
            assert!(seen.insert(code.clone()), "room {room} repeats {code}");
        }
        assert_eq!(RunConfig::MAX_ROOMS, 34_696);
        assert_eq!(
            RunConfig::room_code_for_generation(Some("ABC"), 7, 0),
            "ABC007"
        );
        assert_eq!(
            RunConfig::room_code_for_generation(Some("ABC"), 999, 0),
            "ABC999"
        );
        assert_eq!(
            RunConfig::room_code_for_generation(Some("ABC"), 1_000, 0),
            "ABCA00"
        );
        assert_eq!(
            RunConfig::room_code_for_generation(Some("ABC"), 1_001, 0),
            "ABCA01"
        );
        assert_eq!(
            RunConfig::room_code_for_generation(Some("ABC"), RunConfig::MAX_ROOMS - 1, 0),
            "ABCZZZ"
        );
    }

    /// Why room-replacement churn stays below 1,000 rooms: the server
    /// uppercases a replacement code into the letter-first space.
    #[test]
    fn replacement_codes_overlap_only_the_letter_first_rooms() {
        let decimal: std::collections::HashSet<String> = (0..RunConfig::DECIMAL_ROOMS)
            .map(|room| RunConfig::room_code_for_generation(Some("ABC"), room, 0))
            .collect();
        for room in 0..RunConfig::DECIMAL_ROOMS {
            for generation in 1..=RunConfig::MAX_ROOM_GENERATION {
                let code = RunConfig::room_code_for_generation(Some("ABC"), room, generation)
                    .to_ascii_uppercase();
                assert!(
                    !decimal.contains(&code),
                    "{code} collides with a decimal room"
                );
            }
        }
        assert_eq!(
            RunConfig::room_code_for_generation(Some("ABC"), 0, 1).to_ascii_uppercase(),
            RunConfig::room_code_for_generation(Some("ABC"), RunConfig::DECIMAL_ROOMS, 0)
        );
    }

    #[test]
    #[should_panic(expected = "exceeds the 34696-room code space")]
    fn a_room_past_the_code_space_has_no_code() {
        let _ = RunConfig::room_code_for_generation(None, RunConfig::MAX_ROOMS, 0);
    }

    #[test]
    fn source_addresses_parse_as_a_comma_separated_list() {
        assert_eq!(
            parse_source_addrs("10.0.0.5, 10.0.0.6,,::1").unwrap(),
            vec![
                "10.0.0.5".parse::<std::net::IpAddr>().unwrap(),
                "10.0.0.6".parse().unwrap(),
                "::1".parse().unwrap(),
            ]
        );
        assert!(parse_source_addrs("10.0.0.5,host")
            .unwrap_err()
            .contains("host"));
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::*;

    /// #2042: `v3-msgpack` parses into a v3 encoding on the v3 endpoint, and
    /// an unknown value names every accepted encoding.
    #[test]
    fn v3_msgpack_parses_as_a_v3_encoding() {
        for (raw, encoding, path, v3) in [
            ("v2-json", Encoding::V2Json, "/v2/ws", false),
            ("v3-json", Encoding::V3Json, "/v3/ws", true),
            ("v3-msgpack", Encoding::V3MessagePack, "/v3/ws", true),
        ] {
            assert_eq!(Encoding::parse(raw), Ok(encoding));
            assert_eq!(encoding.ws_path(), path);
            assert_eq!(encoding.is_v3(), v3);
        }
        for raw in ["", "msgpack", "v3-messagepack", "V3MessagePack"] {
            let error = Encoding::parse(raw).unwrap_err();
            assert!(error.contains("\"v3-msgpack\""), "{error}");
        }
        assert_eq!(
            serde_json::to_value(Encoding::V3MessagePack).unwrap(),
            "V3MessagePack"
        );
    }

    /// #2049: `v3-compact` parses into a v3 encoding on the v3 endpoint, the
    /// manifest records it by name, and an unknown value names it among the
    /// accepted encodings.
    #[test]
    fn v3_compact_parses_as_a_v3_encoding() {
        let encoding = Encoding::parse("v3-compact").expect("v3-compact parses");
        assert_eq!(encoding, Encoding::V3Compact);
        assert_eq!(encoding.ws_path(), "/v3/ws");
        assert!(encoding.is_v3());
        assert_eq!(serde_json::to_value(encoding).unwrap(), "V3Compact");
        assert_eq!(
            serde_json::from_value::<Encoding>("V3Compact".into()).unwrap(),
            Encoding::V3Compact
        );
        for raw in [
            "compact",
            "v3-Compact",
            "v3_compact",
            "V3Compact",
            "v3-compact ",
        ] {
            let error = Encoding::parse(raw).unwrap_err();
            assert!(
                error.contains("\"v3-compact\"") && error.contains("\"v3-msgpack\""),
                "{error}"
            );
        }
    }

    /// #2049: only a `v3-compact` run's spawned server turns the compact
    /// switch on; the experiment keeps its own overlay.
    #[test]
    fn the_server_overlay_follows_the_encoding() {
        let compact = RunConfig::server_overlay_for(Encoding::V3Compact, None);
        assert_eq!(compact, RunConfig::compact_overlay());
        assert_eq!(compact["protocol"]["enable_compact_game_data"], true);
        let mut without_switch = compact.clone();
        without_switch["protocol"]
            .as_object_mut()
            .unwrap()
            .remove("enable_compact_game_data");
        assert_eq!(without_switch, RunConfig::default_server_overlay());
        for encoding in [Encoding::V2Json, Encoding::V3Json, Encoding::V3MessagePack] {
            assert_eq!(
                RunConfig::server_overlay_for(encoding, None),
                RunConfig::default_server_overlay()
            );
        }
        assert_eq!(
            RunConfig::server_overlay_for(Encoding::V3Json, Some(Experiment::UnsupportedFormat)),
            RunConfig::unsupported_format_overlay()
        );
    }
}
