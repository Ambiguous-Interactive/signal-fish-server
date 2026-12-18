//! A game-like payload model (#2058).
//!
//! The runner's `padding` and `float-heavy` payloads do not behave like game
//! state: padding compresses far too well, and random floats do not compress
//! at all. This model makes frames that do. It is deterministic from a seed
//! and holds no corpus data: its parameters come only from aggregate figures
//! of two corpora (a native session and a browser two-tab session).
//!
//! A room has one host and other players. Each frame is an 8-byte prefix
//! (`01` and seven zero bytes), a 4-byte ASCII tag, and a body:
//!
//! - `SNP1`, host only: a compact JSON snapshot of N entity records with 22
//!   fields each (about 240 B a record). At each snapshot, a set share of
//!   the entities moves (a smooth random walk), a small share changes one
//!   field, and entities spawn and despawn at a set rate.
//! - `PST1`, each player: a 113-byte binary state (28 little-endian `f32`
//!   fields and a flag byte). A few fields change per frame.
//! - `EVB1`, each player: a 12-byte binary event, often a repeat of the last.
//! - `EVJ1`, each player: a small JSON event.
//! - `EVJ2`, host only: a JSON loot table of 30 items (about 1.6 KB) that
//!   changes a few items per event.
//!
//! Presets:
//!
//! - `static`: the native session, where most consecutive snapshots differ
//!   in 1-2 bytes;
//! - `browser`: the browser session, where a share of the entities moves at
//!   each snapshot;
//! - `active`: every entity moves at each snapshot. No corpus has this; it
//!   is an upper bound on change.
//!
//! The model uses integer units only: positions are tenths, `f32` state
//! fields are hundredths, and probabilities are parts per million.
//!
//! In a payload-model run (`CAPACITY_RUNNER_PAYLOAD_MODEL`), each sender
//! sends its model frames in order, one per scheduled send, at the mean rate
//! of its role ([`ModelParams::mean_period_us`]). [`ModelLedger`] puts each
//! frame in one MessagePack `bin` value and writes the send sequence over
//! the frame's prefix, so the receiver names the send without a ledger map.

use std::fmt::Write as _;

use crate::schedule::splitmix64;

/// One million: probabilities are parts per million.
const PPM: u64 = 1_000_000;

/// The kinds of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum FrameKind {
    Snapshot,
    State,
    Tiny,
    Event,
    Loot,
}

impl FrameKind {
    pub(crate) const ALL: [Self; 5] = [
        Self::Snapshot,
        Self::State,
        Self::Tiny,
        Self::Event,
        Self::Loot,
    ];

    pub(crate) const fn tag(self) -> &'static [u8; 4] {
        match self {
            Self::Snapshot => b"SNP1",
            Self::State => b"PST1",
            Self::Tiny => b"EVB1",
            Self::Event => b"EVJ1",
            Self::Loot => b"EVJ2",
        }
    }
}

/// A model preset. The run config records it by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelPreset {
    Static,
    Browser,
    Active,
}

impl ModelPreset {
    pub(crate) const ALL: [Self; 3] = [Self::Static, Self::Browser, Self::Active];

    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| preset.name() == text)
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Browser => "browser",
            Self::Active => "active",
        }
    }

    /// The parameters of the preset. Rates are periods in microseconds.
    pub(crate) const fn params(self) -> ModelParams {
        match self {
            // Native session aggregates: a 4.87 Hz snapshot of about 18 KB,
            // 125-byte states at 4 Hz and tiny events at 3.7 Hz per player,
            // and a loot table every 2 s.
            Self::Static => ModelParams {
                entities: 78,
                snapshot_period_us: 205_339,
                move_ppm: 0,
                poke_ppm: 20_000,
                spawn_ppm: 10_267,
                state_period_us: 250_000,
                state_changes: 2,
                tiny_period_us: 270_270,
                tiny_repeat_ppm: 850_000,
                event_period_us: 6_666_667,
                loot_period_us: 2_000_000,
                loot_changes: 3,
            },
            // Browser session aggregates: a 2.81 Hz snapshot of about 7 KB,
            // states at 9.5 Hz and tiny events at 8.7 Hz per player.
            Self::Browser => ModelParams {
                entities: 30,
                snapshot_period_us: 355_872,
                move_ppm: 250_000,
                poke_ppm: 0,
                spawn_ppm: 17_794,
                state_period_us: 105_263,
                state_changes: 8,
                tiny_period_us: 114_943,
                tiny_repeat_ppm: 850_000,
                event_period_us: 2_222_222,
                loot_period_us: 16_666_667,
                loot_changes: 12,
            },
            Self::Active => ModelParams {
                entities: 78,
                snapshot_period_us: 205_339,
                move_ppm: 1_000_000,
                poke_ppm: 0,
                spawn_ppm: 41_068,
                state_period_us: 125_000,
                state_changes: 8,
                tiny_period_us: 200_000,
                tiny_repeat_ppm: 500_000,
                event_period_us: 3_333_333,
                loot_period_us: 2_000_000,
                loot_changes: 12,
            },
        }
    }
}

/// The parameters of the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModelParams {
    /// The entity count that the snapshot keeps near.
    pub(crate) entities: usize,
    pub(crate) snapshot_period_us: u64,
    /// The share of entities that move at each snapshot.
    pub(crate) move_ppm: u64,
    /// The share of entities that change one step at each snapshot, in
    /// addition to the moving ones.
    pub(crate) poke_ppm: u64,
    /// The chance of a spawn, and of a despawn above `entities`, at each
    /// snapshot.
    pub(crate) spawn_ppm: u64,
    pub(crate) state_period_us: u64,
    /// The state fields that change per state frame.
    pub(crate) state_changes: usize,
    pub(crate) tiny_period_us: u64,
    /// The chance that a tiny event repeats the last one.
    pub(crate) tiny_repeat_ppm: u64,
    pub(crate) event_period_us: u64,
    pub(crate) loot_period_us: u64,
    /// The loot items that change per loot event.
    pub(crate) loot_changes: usize,
}

impl ModelParams {
    /// The mean period of one sender's frames, in microseconds: the inverse
    /// of the sum of its sources' rates. Every sender sends states, tiny
    /// events and JSON events; the host also sends the snapshot and the loot
    /// table.
    pub(crate) fn mean_period_us(&self, host: bool) -> u64 {
        // Rates in frames per 10^12 microseconds keep the sum exact enough
        // in integers: the shortest period gives at most 10^12 per source.
        const SCALE: u64 = 1_000_000_000_000;
        let mut periods = vec![
            self.state_period_us,
            self.tiny_period_us,
            self.event_period_us,
        ];
        if host {
            periods.extend([self.snapshot_period_us, self.loot_period_us]);
        }
        let rate: u64 = periods
            .into_iter()
            .map(|period| SCALE / period.max(1))
            .sum();
        (SCALE / rate.max(1)).max(1)
    }

    /// The payload memory of one room of `players` for the run's admission
    /// check: about 1 KiB per host entity (the world and its snapshot) and
    /// 1 KiB per player (the state and the current frame). Only the host's
    /// model holds the world and the loot, so the entities count once per
    /// room.
    pub(crate) fn room_payload_bytes(&self, players: u32) -> Option<u64> {
        let entities = u64::try_from(self.entities).ok()?;
        entities.checked_add(u64::from(players))?.checked_mul(1_024)
    }
}

/// One frame of the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelFrame {
    pub(crate) at_us: u64,
    pub(crate) sender: usize,
    pub(crate) kind: FrameKind,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        splitmix64(&mut self.0)
    }

    /// A value in `0..bound` (`bound` > 0).
    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    fn below_i32(&mut self, bound: u32) -> i32 {
        i32::try_from(self.below(u64::from(bound))).unwrap_or(0)
    }

    fn below_usize(&mut self, bound: usize) -> usize {
        usize::try_from(self.below(u64::try_from(bound).unwrap_or(u64::MAX))).unwrap_or(0)
    }

    fn chance(&mut self, ppm: u64) -> bool {
        self.below(PPM) < ppm
    }

    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

const KINDS: [&str; 8] = [
    "grunt", "archer", "mage", "brute", "scout", "healer", "golem", "drone",
];
const STATES: [&str; 6] = ["idle", "walk", "attack", "cast", "hurt", "flee"];

/// Write `tenths` as a decimal with one digit after the point.
fn write_tenths(out: &mut String, tenths: i32) {
    let sign = if tenths < 0 { "-" } else { "" };
    let magnitude = tenths.unsigned_abs();
    let _ = write!(out, "{sign}{}.{}", magnitude / 10, magnitude % 10);
}

#[derive(Debug, Clone)]
struct Entity {
    id: u64,
    kind: usize,
    team: u64,
    /// Tenths.
    x: i32,
    z: i32,
    vx: i32,
    vz: i32,
    /// Tenths of a radian, in `0..62`.
    rot: i32,
    hp: i32,
    hp_max: i32,
    mp: u64,
    level: u64,
    state: usize,
    target: i32,
    cooldowns: [u64; 3],
    anim: u64,
}

impl Entity {
    fn spawn(rng: &mut Rng, id: u64) -> Self {
        let hp_max = 50 + 10 * rng.below_i32(10);
        Self {
            id,
            kind: rng.below_usize(KINDS.len()),
            team: rng.below(3),
            x: rng.below_i32(2_000) - 1_000,
            z: rng.below_i32(2_000) - 1_000,
            vx: 0,
            vz: 0,
            rot: rng.below_i32(62),
            hp: hp_max,
            hp_max,
            mp: rng.below(100),
            level: 1 + rng.below(9),
            state: 0,
            target: -1,
            cooldowns: [0; 3],
            anim: 0,
        }
    }

    /// One step of a smooth random walk: the velocity changes now and then,
    /// and the position follows it.
    fn step(&mut self, rng: &mut Rng) {
        if rng.chance(200_000) {
            self.vx = (self.vx + rng.below_i32(9) - 4).clamp(-20, 20);
            self.vz = (self.vz + rng.below_i32(9) - 4).clamp(-20, 20);
            self.rot = (self.rot + rng.below_i32(9) - 4).rem_euclid(62);
        }
        self.x += self.vx / 5;
        self.z += self.vz / 5;
        self.anim = (self.anim + 1) % 30;
        if rng.chance(100_000) {
            self.state = rng.below_usize(STATES.len());
        }
        if rng.chance(50_000) {
            self.hp = (self.hp - rng.below_i32(8)).max(1);
        }
        if rng.chance(50_000) {
            self.target = rng.below_i32(64) - 1;
        }
        for cooldown in &mut self.cooldowns {
            *cooldown = match *cooldown {
                0 if rng.chance(50_000) => rng.below(9),
                0 => 0,
                left => left - 1,
            };
        }
    }

    fn write_json(&self, out: &mut String) {
        let kind = KINDS.get(self.kind).copied().unwrap_or("grunt");
        let state = STATES.get(self.state).copied().unwrap_or("idle");
        let _ = write!(
            out,
            r#"{{"id":{},"kind":"{kind}","team":{},"x":"#,
            self.id, self.team
        );
        write_tenths(out, self.x);
        out.push_str(r#","y":0.0,"z":"#);
        write_tenths(out, self.z);
        out.push_str(r#","vx":"#);
        write_tenths(out, self.vx);
        out.push_str(r#","vy":0.0,"vz":"#);
        write_tenths(out, self.vz);
        out.push_str(r#","rot":"#);
        write_tenths(out, self.rot);
        let [cd1, cd2, cd3] = self.cooldowns;
        let _ = write!(
            out,
            r#","hp":{},"hpmax":{},"mp":{},"lvl":{},"state":"{state}","target":{},"cd1":{cd1},"cd2":{cd2},"cd3":{cd3},"alive":true,"visible":true,"anim":{}}}"#,
            self.hp, self.hp_max, self.mp, self.level, self.target, self.anim
        );
    }
}

fn frame(kind: FrameKind, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12 + body.len());
    bytes.extend_from_slice(&1u64.to_le_bytes());
    bytes.extend_from_slice(kind.tag());
    bytes.extend_from_slice(body);
    bytes
}

/// The host's entity table.
#[derive(Debug, Clone)]
struct World {
    entities: Vec<Entity>,
    next_id: u64,
    tick: u64,
}

impl World {
    fn new(rng: &mut Rng, count: usize) -> Self {
        let entities: Vec<Entity> = (0..count)
            .map(|id| Entity::spawn(rng, u64::try_from(id).unwrap_or(u64::MAX)))
            .collect();
        let next_id = u64::try_from(entities.len()).unwrap_or(u64::MAX);
        Self {
            entities,
            next_id,
            tick: 0,
        }
    }

    fn snapshot(&mut self, rng: &mut Rng, params: &ModelParams) -> Vec<u8> {
        self.tick += 1;
        for entity in &mut self.entities {
            if rng.chance(params.move_ppm) || rng.chance(params.poke_ppm) {
                entity.step(rng);
            }
        }
        if rng.chance(params.spawn_ppm) {
            self.entities.push(Entity::spawn(rng, self.next_id));
            self.next_id += 1;
        }
        if self.entities.len() > params.entities && rng.chance(params.spawn_ppm) {
            let gone = rng.below_usize(self.entities.len());
            self.entities.remove(gone);
        }
        let mut body = String::with_capacity(self.entities.len() * 260 + 96);
        let _ = write!(body, r#"{{"tick":{},"mode":2,"wave":3,"ents":["#, self.tick);
        for (index, entity) in self.entities.iter().enumerate() {
            if index > 0 {
                body.push(',');
            }
            entity.write_json(&mut body);
        }
        body.push_str(r#"],"props":[],"score":[1200,850]}"#);
        frame(FrameKind::Snapshot, body.as_bytes())
    }
}

/// A player's binary state: 8 smooth fields and 20 whole-number fields, in
/// hundredths, and a flag byte.
#[derive(Debug, Clone)]
struct PlayerState {
    hundredths: [i16; 28],
    flag: u8,
}

impl PlayerState {
    const SMOOTH: usize = 8;

    fn new(rng: &mut Rng) -> Self {
        let mut hundredths = [0i16; 28];
        for (index, value) in hundredths.iter_mut().enumerate() {
            let raw = if index < Self::SMOOTH {
                rng.below(5_000)
            } else {
                100 * rng.below(10)
            };
            *value = i16::try_from(raw).unwrap_or(0);
        }
        Self {
            hundredths,
            flag: 0,
        }
    }

    fn frame(&mut self, rng: &mut Rng, changes: usize) -> Vec<u8> {
        for _ in 0..changes {
            let index = rng.below_usize(self.hundredths.len());
            let delta = i16::try_from(rng.below(41)).unwrap_or(0) - 20;
            let whole = i16::try_from(100 * rng.below(10)).unwrap_or(0);
            if let Some(value) = self.hundredths.get_mut(index) {
                *value = if index < Self::SMOOTH {
                    value.saturating_add(delta)
                } else {
                    whole
                };
            }
        }
        if rng.chance(50_000) {
            self.flag = rng.byte();
        }
        let mut body = Vec::with_capacity(4 * self.hundredths.len() + 1);
        for value in self.hundredths {
            body.extend_from_slice(&(f32::from(value) / 100.0).to_le_bytes());
        }
        body.push(self.flag);
        frame(FrameKind::State, &body)
    }
}

/// The host's loot table: `[id, kind, qty, x, z]` per item.
#[derive(Debug, Clone)]
struct Loot {
    items: Vec<(u64, usize, u64, i32, i32)>,
}

impl Loot {
    fn new(rng: &mut Rng) -> Self {
        let items = (0..30)
            .map(|_| {
                (
                    rng.below(500),
                    rng.below_usize(KINDS.len()),
                    1 + rng.below(5),
                    rng.below_i32(2_000) - 1_000,
                    rng.below_i32(2_000) - 1_000,
                )
            })
            .collect();
        Self { items }
    }

    fn frame(&mut self, rng: &mut Rng, changes: usize) -> Vec<u8> {
        for _ in 0..changes {
            let index = rng.below_usize(self.items.len());
            let qty = 1 + rng.below(5);
            let x = rng.below_i32(2_000) - 1_000;
            if let Some(item) = self.items.get_mut(index) {
                item.2 = qty;
                item.3 = x;
            }
        }
        let mut body = String::from(r#"{"ev":"loot","items":["#);
        for (index, (id, kind, qty, x, z)) in self.items.iter().enumerate() {
            if index > 0 {
                body.push(',');
            }
            let kind = KINDS.get(*kind).copied().unwrap_or("grunt");
            let _ = write!(body, r#"{{"id":{id},"kind":"{kind}","qty":{qty},"x":"#);
            write_tenths(&mut body, *x);
            body.push_str(r#","z":"#);
            write_tenths(&mut body, *z);
            body.push('}');
        }
        body.push_str("]}");
        frame(FrameKind::Loot, body.as_bytes())
    }
}

/// One periodic source of a sender.
#[derive(Debug, Clone)]
struct Source {
    kind: FrameKind,
    period_us: u64,
    next_at_us: u64,
}

/// The frames of one sender, in time order.
#[derive(Debug, Clone)]
pub(crate) struct SenderModel {
    sender: usize,
    params: ModelParams,
    rng: Rng,
    sources: Vec<Source>,
    world: Option<World>,
    loot: Option<Loot>,
    state: PlayerState,
    last_tiny: [u8; 12],
}

impl SenderModel {
    /// The model of `sender` in a room whose model seed is `seed`. Sender 0
    /// is the host.
    pub(crate) fn new(params: ModelParams, seed: u64, sender: usize) -> Self {
        let sender_salt = u64::try_from(sender).unwrap_or(u64::MAX);
        let mut rng = Rng(seed
            ^ sender_salt
                .wrapping_add(1)
                .wrapping_mul(0xA076_1D64_78BD_642F));
        let host = sender == 0;
        let mut sources = Vec::new();
        let mut add = |rng: &mut Rng, kind, period_us: u64| {
            let period_us = period_us.max(1);
            sources.push(Source {
                kind,
                period_us,
                next_at_us: rng.below(period_us),
            });
        };
        if host {
            add(&mut rng, FrameKind::Snapshot, params.snapshot_period_us);
            add(&mut rng, FrameKind::Loot, params.loot_period_us);
        }
        add(&mut rng, FrameKind::State, params.state_period_us);
        add(&mut rng, FrameKind::Tiny, params.tiny_period_us);
        add(&mut rng, FrameKind::Event, params.event_period_us);
        let world = host.then(|| World::new(&mut rng, params.entities));
        let loot = host.then(|| Loot::new(&mut rng));
        let state = PlayerState::new(&mut rng);
        Self {
            sender,
            params,
            rng,
            sources,
            world,
            loot,
            state,
            last_tiny: [0; 12],
        }
    }

    /// The time of the next frame.
    pub(crate) fn next_at_us(&self) -> u64 {
        self.sources
            .iter()
            .map(|source| source.next_at_us)
            .min()
            .unwrap_or(u64::MAX)
    }

    /// The next frame. Sources due at the same time go in kind order.
    pub(crate) fn next_frame(&mut self) -> ModelFrame {
        let due = self
            .sources
            .iter_mut()
            .min_by_key(|source| (source.next_at_us, source.kind));
        let (at_us, kind) = match due {
            Some(source) => {
                let due = (source.next_at_us, source.kind);
                source.next_at_us = source.next_at_us.saturating_add(source.period_us);
                due
            }
            None => (u64::MAX, FrameKind::Tiny),
        };
        let bytes = self.make(kind);
        ModelFrame {
            at_us,
            sender: self.sender,
            kind,
            bytes,
        }
    }

    fn make(&mut self, kind: FrameKind) -> Vec<u8> {
        let rng = &mut self.rng;
        match kind {
            FrameKind::Snapshot => self
                .world
                .as_mut()
                .map(|world| world.snapshot(rng, &self.params))
                .unwrap_or_default(),
            FrameKind::Loot => self
                .loot
                .as_mut()
                .map(|loot| loot.frame(rng, self.params.loot_changes))
                .unwrap_or_default(),
            FrameKind::State => self.state.frame(rng, self.params.state_changes),
            FrameKind::Tiny => {
                if !rng.chance(self.params.tiny_repeat_ppm) {
                    for byte in &mut self.last_tiny {
                        *byte = rng.byte();
                    }
                }
                frame(FrameKind::Tiny, &self.last_tiny)
            }
            FrameKind::Event => {
                let item = rng.below(40);
                let slot = rng.below(8);
                let x = rng.below_i32(1_000);
                let z = rng.below_i32(1_000);
                let mut body = format!(
                    r#"{{"ev":"use","who":{},"item":{item},"slot":{slot},"at":["#,
                    self.sender
                );
                write_tenths(&mut body, x);
                body.push(',');
                write_tenths(&mut body, z);
                body.push_str("]}");
                frame(FrameKind::Event, body.as_bytes())
            }
        }
    }
}

/// The model seed of `room` in a run whose seed is `run_seed`.
pub(crate) fn room_seed(run_seed: u64, room: u32) -> u64 {
    let mut state = run_seed ^ (u64::from(room) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    splitmix64(&mut state)
}

/// The smallest model frame: the prefix and the tag.
const FRAME_HEAD_BYTES: usize = 12;

/// One sender's payloads in a payload-model run: the sender's model frames
/// in order, one per send. Each payload is one MessagePack `bin` value that
/// holds the frame, with the send sequence (`u64`, little endian) written
/// over the frame's 8-byte prefix. The receiver reads the sequence back with
/// [`decode_model_ledger`]; the compact sender index names the sender.
pub(crate) struct ModelLedger {
    source: FrameSource,
    next_seq: u64,
    current: Option<(u64, Vec<u8>)>,
}

/// Where a ledger gets its frames: a sender model, or a captured track that
/// it replays in order and from the start again at its end (#2058), one
/// frame per send or in a batch run (#2050) one tick per send.
enum FrameSource {
    Model(Box<SenderModel>),
    Track {
        frames: crate::corpus::Track,
        next: usize,
    },
    Ticks {
        frames: crate::corpus::Track,
        ticks: crate::corpus::Ticks,
        next: usize,
    },
}

impl FrameSource {
    /// Append the payload of the next send to `out`, with `seq` over each
    /// frame's prefix: one model payload, or in a batch run (#2050) the
    /// tick's batch body. A tick's frames are read in place, never copied.
    fn write_next(&mut self, seq: u64, out: &mut Vec<u8>) -> Result<(), String> {
        match self {
            Self::Model(model) => write_model_payload(out, &model.next_frame().bytes, seq),
            Self::Track { frames, next } => {
                let frame = frames.get(*next % frames.len().max(1));
                *next = next.wrapping_add(1);
                write_model_payload(out, frame.map_or(&[][..], |frame| frame), seq)
            }
            Self::Ticks {
                frames,
                ticks,
                next,
            } => {
                let tick = ticks
                    .get(*next % ticks.len().max(1))
                    .cloned()
                    .unwrap_or_default();
                *next = next.wrapping_add(1);
                let tick = frames.get(tick).unwrap_or_default();
                if tick.is_empty() {
                    return Err("a batch send has no frames".to_string());
                }
                out.reserve(
                    tick.iter()
                        .map(|frame| batch_message_bytes(frame.len()))
                        .sum(),
                );
                // Each message is a varint length and one model payload, and
                // every message carries the send's seq.
                for frame in tick.iter() {
                    write_varint(out, bin_header_len(frame.len()) + frame.len())?;
                    write_model_payload(out, frame, seq)?;
                }
                Ok(())
            }
        }
    }
}

impl ModelLedger {
    /// The ledger of `player` (0 is the host) in `room`.
    pub(crate) fn new(preset: ModelPreset, run_seed: u64, room: u32, player: u32) -> Self {
        let sender = usize::try_from(player).unwrap_or(usize::MAX);
        Self {
            source: FrameSource::Model(Box::new(SenderModel::new(
                preset.params(),
                room_seed(run_seed, room),
                sender,
            ))),
            next_seq: 0,
            current: None,
        }
    }

    /// The ledger that replays a captured track (#2058).
    pub(crate) fn from_track(frames: crate::corpus::Track) -> Self {
        Self {
            source: FrameSource::Track { frames, next: 0 },
            next_seq: 0,
            current: None,
        }
    }

    /// The ledger that replays a captured track one tick per send, each
    /// payload a batch body (#2050, [`decode_model_batch`]).
    pub(crate) fn from_ticks(frames: crate::corpus::Track, ticks: crate::corpus::Ticks) -> Self {
        Self {
            source: FrameSource::Ticks {
                frames,
                ticks,
                next: 0,
            },
            next_seq: 0,
            current: None,
        }
    }

    /// The MessagePack payload of send `seq`. Sends go in sequence order. A
    /// send that is prepared again (a session that ends before the write)
    /// gets the same bytes.
    pub(crate) fn payload(&mut self, seq: u64) -> Result<&[u8], String> {
        let cached = matches!(&self.current, Some((current, _)) if *current == seq);
        if !cached {
            if seq != self.next_seq {
                return Err(format!(
                    "model payloads go in sequence order: the next is {}, not {seq}",
                    self.next_seq
                ));
            }
            let mut payload = Vec::new();
            self.source.write_next(seq, &mut payload)?;
            self.current = Some((seq, payload));
            self.next_seq = seq + 1;
        }
        Ok(self
            .current
            .as_ref()
            .map(|(_, payload)| payload.as_slice())
            .unwrap_or_default())
    }
}

/// Append one model payload to `out`: `frame` with `seq` written over its
/// 8-byte prefix, in one MessagePack `bin` value.
fn write_model_payload(out: &mut Vec<u8>, frame: &[u8], seq: u64) -> Result<(), String> {
    let Some(rest) = frame.get(8..).filter(|_| frame.len() >= FRAME_HEAD_BYTES) else {
        return Err(format!("model frame of {} bytes has no head", frame.len()));
    };
    let len = u32::try_from(frame.len())
        .map_err(|_| format!("model frame of {} bytes exceeds a bin32", frame.len()))?;
    out.reserve(bin_header_len(frame.len()) + frame.len());
    rmp::encode::write_bin_len(out, len)
        .map_err(|error| format!("encode model payload: {error}"))?;
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(rest);
    Ok(())
}

/// The MessagePack `bin` header of a value of `len` bytes.
fn bin_header_len(len: usize) -> usize {
    match len {
        0..=0xFF => 2,
        0x100..=0xFFFF => 3,
        _ => 5,
    }
}

/// The bytes of one message of a batch body (#2050) for a frame of
/// `frame_len` bytes: the varint length, the `bin` header and the frame.
pub(crate) fn batch_message_bytes(frame_len: usize) -> usize {
    let message = frame_len.saturating_add(bin_header_len(frame_len));
    message.saturating_add(varint_len(message))
}

/// The length of `value` as a LEB128 varint.
fn varint_len(value: usize) -> usize {
    let bits = usize::BITS - value.max(1).leading_zeros();
    usize::try_from(bits.div_ceil(7)).unwrap_or(usize::MAX)
}

/// Append `value` (at most `u32::MAX`) as a LEB128 varint.
fn write_varint(out: &mut Vec<u8>, value: usize) -> Result<(), String> {
    let mut rest = u32::try_from(value)
        .map_err(|_| format!("batch message of {value} bytes exceeds a u32 varint"))?;
    loop {
        let byte = u8::try_from(rest & 0x7F).unwrap_or(0);
        rest >>= 7;
        if rest == 0 {
            out.push(byte);
            return Ok(());
        }
        out.push(byte | 0x80);
    }
}

/// Read one LEB128 varint of at most 5 bytes that fits a `u32`.
fn read_varint(input: &mut &[u8]) -> Option<u32> {
    let mut value = 0_u64;
    for (index, byte) in input.iter().copied().enumerate().take(5) {
        value |= u64::from(byte & 0x7F) << (7 * index);
        if byte & 0x80 == 0 {
            *input = input.get(index + 1..)?;
            return u32::try_from(value).ok();
        }
    }
    None
}

/// The send sequence and message count of a batch body (#2050): one or
/// more messages, each a varint length and one model payload
/// ([`decode_model_ledger`]), every message with the same sequence, at most
/// [`crate::corpus::MAX_TICK_MESSAGES`], and nothing after the last. Any
/// other body is `None`.
pub(crate) fn decode_model_batch(body: &[u8]) -> Option<(u64, u64)> {
    let mut rest = body;
    let (mut seq, mut messages) = (None, 0_usize);
    while !rest.is_empty() {
        let len = usize::try_from(read_varint(&mut rest)?).ok()?;
        let message = rest.get(..len)?;
        rest = rest.get(len..)?;
        let message_seq = decode_model_ledger(message)?;
        if *seq.get_or_insert(message_seq) != message_seq {
            return None;
        }
        messages += 1;
        if messages > crate::corpus::MAX_TICK_MESSAGES {
            return None;
        }
    }
    Some((seq?, u64::try_from(messages).ok()?))
}

/// Whether `tag` can name a frame: four ASCII letters or digits. Model tags
/// and the tags of a replayed capture (#2058) are such tags.
pub(crate) fn is_frame_tag(tag: &[u8]) -> bool {
    tag.len() == 4 && tag.iter().all(u8::is_ascii_alphanumeric)
}

/// The send sequence of a payload-model or corpus payload: one MessagePack
/// `bin` value that holds a frame with a frame tag ([`is_frame_tag`]), and
/// nothing after it. Any other payload is `None`.
pub(crate) fn decode_model_ledger(payload: &[u8]) -> Option<u64> {
    let mut rest = payload;
    let len = rmp::decode::read_bin_len(&mut rest).ok()?;
    if usize::try_from(len).ok()? != rest.len() || rest.len() < FRAME_HEAD_BYTES {
        return None;
    }
    if !is_frame_tag(rest.get(8..FRAME_HEAD_BYTES)?) {
        return None;
    }
    let seq = rest.get(..8)?.try_into().ok()?;
    Some(u64::from_le_bytes(seq))
}

/// Every frame of a room before `end_us`, in time order (ties in sender
/// order).
pub(crate) fn room_frames(
    params: ModelParams,
    seed: u64,
    players: usize,
    end_us: u64,
) -> Vec<ModelFrame> {
    let mut senders: Vec<SenderModel> = (0..players)
        .map(|sender| SenderModel::new(params, seed, sender))
        .collect();
    let mut frames = Vec::new();
    loop {
        let next = senders
            .iter_mut()
            .filter(|sender| sender.next_at_us() < end_us)
            .min_by_key(|sender| (sender.next_at_us(), sender.sender));
        let Some(sender) = next else {
            break;
        };
        frames.push(sender.next_frame());
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{encode_zstd, StreamEncoder};

    const SECOND_US: u64 = 1_000_000;

    fn count_u64(value: usize) -> u64 {
        u64::try_from(value).unwrap_or(u64::MAX)
    }

    #[test]
    fn the_model_is_deterministic_for_a_seed() {
        for preset in ModelPreset::ALL {
            let first = room_frames(preset.params(), 7, 3, 5 * SECOND_US);
            assert_eq!(first, room_frames(preset.params(), 7, 3, 5 * SECOND_US));
            assert_ne!(
                first,
                room_frames(preset.params(), 8, 3, 5 * SECOND_US),
                "{}",
                preset.name()
            );
        }
    }

    #[test]
    fn presets_parse_by_name() {
        for preset in ModelPreset::ALL {
            assert_eq!(ModelPreset::parse(preset.name()), Some(preset));
        }
        assert_eq!(ModelPreset::parse("padding"), None);
    }

    #[test]
    fn frames_follow_the_rates_and_roles() {
        let seconds = 60;
        for preset in ModelPreset::ALL {
            let params = preset.params();
            let frames = room_frames(params, 1, 3, seconds * SECOND_US);
            assert!(frames.windows(2).all(|pair| pair[0].at_us <= pair[1].at_us));
            for kind in FrameKind::ALL {
                let period_us = match kind {
                    FrameKind::Snapshot => params.snapshot_period_us,
                    FrameKind::Loot => params.loot_period_us,
                    FrameKind::State => params.state_period_us,
                    FrameKind::Tiny => params.tiny_period_us,
                    FrameKind::Event => params.event_period_us,
                };
                let host_only = matches!(kind, FrameKind::Snapshot | FrameKind::Loot);
                for sender in 0..3 {
                    let count = count_u64(
                        frames
                            .iter()
                            .filter(|frame| frame.sender == sender && frame.kind == kind)
                            .count(),
                    );
                    let expected = if host_only && sender > 0 {
                        0
                    } else {
                        seconds * SECOND_US / period_us
                    };
                    assert!(
                        count.abs_diff(expected) <= 1,
                        "{} {kind:?} sender {sender}: {count} frames, expected {expected}",
                        preset.name()
                    );
                }
            }
            for frame in &frames {
                assert_eq!(&frame.bytes[..8], &1u64.to_le_bytes());
                assert_eq!(&frame.bytes[8..12], frame.kind.tag());
                let body = &frame.bytes[12..];
                match frame.kind {
                    FrameKind::State => assert_eq!(body.len(), 113),
                    FrameKind::Tiny => assert_eq!(body.len(), 12),
                    _ => {
                        let text = std::str::from_utf8(body).expect("JSON text");
                        assert!(text.starts_with('{') && text.ends_with('}'), "{text}");
                    }
                }
            }
        }
    }

    /// Snapshot sizes, and how consecutive snapshots differ. In the native
    /// corpus, 85% of consecutive snapshots keep their length, and the
    /// median one changes 1 byte. In the browser corpus, 9% keep their
    /// length. The `browser` model keeps more (about 35%): its moves change
    /// fewer digits. More change would move its codec ratios away from the
    /// corpus figures, which are the model's acceptance check.
    #[test]
    fn snapshots_keep_their_size_and_change_as_the_preset_says() {
        for (preset, size_range, same_length_percent, changed_median) in [
            (ModelPreset::Static, 15_000..22_000, 70..=95, Some(0..=4)),
            (ModelPreset::Browser, 6_000..8_500, 0..=45, None),
            (ModelPreset::Active, 15_000..22_000, 0..=30, None),
        ] {
            let frames = room_frames(preset.params(), 3, 2, 60 * SECOND_US);
            let snapshots: Vec<&[u8]> = frames
                .iter()
                .filter(|frame| frame.kind == FrameKind::Snapshot)
                .map(|frame| frame.bytes.as_slice())
                .collect();
            let mut sizes: Vec<usize> = snapshots.iter().map(|bytes| bytes.len()).collect();
            sizes.sort_unstable();
            let median = sizes[sizes.len() / 2];
            assert!(
                size_range.contains(&median),
                "{}: median snapshot {median} B",
                preset.name()
            );
            let mut changed: Vec<usize> = snapshots
                .windows(2)
                .filter(|pair| pair[0].len() == pair[1].len())
                .map(|pair| pair[0].iter().zip(pair[1]).filter(|(a, b)| a != b).count())
                .collect();
            let same_length = 100 * changed.len() / (snapshots.len() - 1);
            assert!(
                same_length_percent.contains(&same_length),
                "{}: {same_length}% of consecutive snapshots keep their length",
                preset.name()
            );
            if let Some(range) = changed_median {
                changed.sort_unstable();
                let median = changed[changed.len() / 2];
                assert!(
                    range.contains(&median),
                    "{}: median changed bytes {median}",
                    preset.name()
                );
            }
        }
    }

    /// Codec ratios of a two-player room over 120 s: `zstd` per frame, and
    /// one `zstd_stream` per sender with a 128 KiB window, both at level 3.
    fn ratios(preset: ModelPreset, seed: u64) -> (f64, f64) {
        let frames = room_frames(preset.params(), seed, 2, 120 * SECOND_US);
        let mut streams: Vec<StreamEncoder> = (0..2)
            .map(|_| StreamEncoder::new().expect("stream encoder"))
            .collect();
        let (mut raw, mut stateless, mut stream) = (0usize, 0usize, 0usize);
        let mut started = [false; 2];
        for frame in &frames {
            raw += frame.bytes.len();
            stateless += encode_zstd(&frame.bytes).expect("zstd").len();
            let reset = !started[frame.sender];
            started[frame.sender] = true;
            stream += streams[frame.sender]
                .encode(&frame.bytes, reset)
                .expect("zstd_stream")
                .len();
        }
        let ratio = |bytes: usize| {
            f64::from(u32::try_from(bytes).expect("fits"))
                / f64::from(u32::try_from(raw).expect("fits"))
        };
        (ratio(stateless), ratio(stream))
    }

    /// The acceptance check of #2058: the `static` preset's codec ratios are
    /// within 25% of the native corpus figures (`zstd` 14.0%, `zstd_stream`
    /// 1.36% with a 128 KiB window), and the `browser` preset's are within
    /// 25% of the browser corpus figures (`zstd` 26.5%, `zstd_stream`
    /// 5.97%). The targets are aggregates; the test uses no corpus data.
    #[test]
    fn codec_ratios_match_the_corpus_aggregates() {
        for (preset, zstd_target, stream_target) in [
            (ModelPreset::Static, 0.140, 0.0136),
            (ModelPreset::Browser, 0.265, 0.0597),
        ] {
            for seed in [1, 2] {
                let (zstd, stream) = ratios(preset, seed);
                let context = format!(
                    "{} seed {seed}: zstd {:.2}%, zstd_stream {:.3}%",
                    preset.name(),
                    zstd * 100.0,
                    stream * 100.0
                );
                assert!(
                    (zstd / zstd_target - 1.0).abs() <= 0.25,
                    "{context}: zstd target {zstd_target}"
                );
                assert!(
                    (stream / stream_target - 1.0).abs() <= 0.25,
                    "{context}: zstd_stream target {stream_target}"
                );
            }
        }
    }

    #[test]
    fn presets_serialize_by_name() {
        for preset in ModelPreset::ALL {
            let json = serde_json::to_value(preset).expect("serialize");
            assert_eq!(json, preset.name());
            assert_eq!(
                serde_json::from_value::<ModelPreset>(json).expect("parse"),
                preset
            );
        }
    }

    #[test]
    fn the_mean_period_matches_the_frames_of_each_role() {
        // The static preset: 13.22 host frames and 7.85 player frames a
        // second.
        let params = ModelPreset::Static.params();
        assert_eq!(params.mean_period_us(true), 75_642);
        assert_eq!(params.mean_period_us(false), 127_388);
        let seconds = 120;
        for preset in ModelPreset::ALL {
            let params = preset.params();
            for (sender, host) in [(0, true), (1, false)] {
                let mut model = SenderModel::new(params, 3, sender);
                let mut frames = 0_u64;
                while model.next_at_us() < seconds * SECOND_US {
                    model.next_frame();
                    frames += 1;
                }
                let expected = seconds * SECOND_US / params.mean_period_us(host);
                assert!(
                    frames.abs_diff(expected) <= 5,
                    "{} sender {sender}: {frames} frames, expected {expected}",
                    preset.name()
                );
            }
        }
    }

    #[test]
    fn the_model_ledger_names_each_send_and_repeats_a_prepared_one() {
        let mut ledger = ModelLedger::new(ModelPreset::Static, 9, 2, 0);
        let mut kinds = std::collections::BTreeSet::new();
        for seq in 0..200 {
            let payload = ledger.payload(seq).expect("payload").to_vec();
            assert_eq!(decode_model_ledger(&payload), Some(seq));
            assert_eq!(ledger.payload(seq).expect("again"), payload.as_slice());
            let mut rest = payload.as_slice();
            let len = rmp::decode::read_bin_len(&mut rest).expect("bin");
            assert_eq!(count_u64(rest.len()), u64::from(len));
            kinds.insert(rest[8..12].to_vec());
        }
        // The host sends every kind within 200 frames (15 s).
        assert_eq!(kinds.len(), FrameKind::ALL.len());
        assert!(
            ledger.payload(201).is_err(),
            "a skipped sequence is refused"
        );
        assert!(
            ledger.payload(198).is_err(),
            "an earlier sequence is refused"
        );
        // The same sender in the same room makes the same frames.
        let mut again = ModelLedger::new(ModelPreset::Static, 9, 2, 0);
        let mut other_room = ModelLedger::new(ModelPreset::Static, 9, 3, 0);
        let first = again.payload(0).expect("payload").to_vec();
        assert_eq!(
            first,
            ModelLedger::new(ModelPreset::Static, 9, 2, 0)
                .payload(0)
                .expect("payload")
        );
        assert_ne!(first, other_room.payload(0).expect("payload"));
    }

    #[test]
    fn a_track_ledger_replays_its_frames_in_a_loop() {
        let frames: crate::corpus::Track = vec![
            b"\x01\0\0\0\0\0\0\0ABC1one".to_vec().into_boxed_slice(),
            b"\x02\0\0\0\0\0\0\0XYZ9second".to_vec().into_boxed_slice(),
        ]
        .into();
        let mut ledger = ModelLedger::from_track(frames.clone());
        for seq in 0..5_u64 {
            let payload = ledger.payload(seq).expect("payload").to_vec();
            assert_eq!(decode_model_ledger(&payload), Some(seq));
            let mut rest = payload.as_slice();
            rmp::decode::read_bin_len(&mut rest).expect("bin");
            let frame = &frames[usize::try_from(seq % 2).expect("index")];
            assert_eq!(&rest[..8], &seq.to_le_bytes());
            assert_eq!(&rest[8..], &frame[8..]);
        }
        assert!(ledger.payload(7).is_err());
        assert!(is_frame_tag(b"MVS5") && !is_frame_tag(b"MV-5") && !is_frame_tag(b"MVS"));
    }

    #[test]
    fn the_model_ledger_refuses_other_payloads() {
        let mut ledger = ModelLedger::new(ModelPreset::Browser, 1, 0, 1);
        let payload = ledger.payload(0).expect("payload").to_vec();
        let mut trailing = payload.clone();
        trailing.push(0);
        assert_eq!(decode_model_ledger(&trailing), None);
        assert_eq!(decode_model_ledger(&payload[..payload.len() - 1]), None);
        let mut unknown_tag = payload.clone();
        let mut rest = payload.as_slice();
        rmp::decode::read_bin_len(&mut rest).expect("bin");
        unknown_tag[payload.len() - rest.len() + 8] = b'-';
        assert_eq!(decode_model_ledger(&unknown_tag), None);
        // A short frame and a MessagePack string are no model payloads.
        assert_eq!(decode_model_ledger(&[0xc4, 4, 0, 0, 0, 0]), None);
        let mut text = Vec::new();
        rmp::encode::write_str(&mut text, "0123456789abcdef").expect("str");
        assert_eq!(decode_model_ledger(&text), None);
    }

    /// #2050: a tick ledger sends each tick as one batch body. Each message
    /// is a varint length and a model payload with the send's seq, in the
    /// track's order, and the ticks repeat at the track's end.
    #[test]
    fn a_tick_ledger_sends_each_tick_as_one_batch_body() {
        let long = [b"\x03\0\0\0\0\0\0\0LONG".as_slice(), &[b'x'; 300]].concat();
        let frames: crate::corpus::Track = vec![
            b"\x01\0\0\0\0\0\0\0ABC1one".to_vec().into_boxed_slice(),
            b"\x02\0\0\0\0\0\0\0XYZ9second".to_vec().into_boxed_slice(),
            long.clone().into_boxed_slice(),
        ]
        .into();
        let ticks: crate::corpus::Ticks = vec![0..2, 2..3].into();
        let mut ledger = ModelLedger::from_ticks(frames.clone(), ticks);
        for seq in 0..4_u64 {
            let body = ledger.payload(seq).expect("batch").to_vec();
            let tick: &[usize] = if seq % 2 == 0 { &[0, 1] } else { &[2] };
            assert_eq!(
                decode_model_batch(&body),
                Some((seq, count_u64(tick.len()))),
                "seq {seq}"
            );
            assert_eq!(
                body.len(),
                tick.iter()
                    .map(|&index| batch_message_bytes(frames[index].len()))
                    .sum::<usize>(),
                "seq {seq}"
            );
            let mut rest = body.as_slice();
            for &index in tick {
                let len = usize::try_from(read_varint(&mut rest).expect("varint")).expect("len");
                let message = &rest[..len];
                rest = &rest[len..];
                assert_eq!(decode_model_ledger(message), Some(seq));
                let mut frame = message;
                rmp::decode::read_bin_len(&mut frame).expect("bin");
                assert_eq!(&frame[8..], &frames[index][8..], "seq {seq}");
            }
            assert!(rest.is_empty());
        }
        // A 300-byte frame needs a bin16 header and a 2-byte varint.
        assert_eq!(batch_message_bytes(long.len()), long.len() + 3 + 2);
        assert_eq!(batch_message_bytes(20), 20 + 2 + 1);
    }

    /// #2050: a batch body with messages of two seqs, bytes after its last
    /// message, a cut message, no message, or a plain payload is refused.
    #[test]
    fn the_batch_decoder_refuses_other_bodies() {
        let frames: crate::corpus::Track = vec![
            b"\x01\0\0\0\0\0\0\0ABC1one".to_vec().into_boxed_slice(),
            b"\x02\0\0\0\0\0\0\0XYZ9second".to_vec().into_boxed_slice(),
        ]
        .into();
        let one_tick: crate::corpus::Ticks = std::iter::once(0..2).collect();
        let mut ledger = ModelLedger::from_ticks(frames.clone(), one_tick);
        let first = ledger.payload(0).expect("batch").to_vec();
        let second = ledger.payload(1).expect("batch").to_vec();
        assert_eq!(decode_model_batch(&first), Some((0, 2)));
        let split = {
            let mut rest = first.as_slice();
            let len = usize::try_from(read_varint(&mut rest).expect("varint")).expect("len");
            first.len() - rest.len() + len
        };
        let mixed = [&first[..split], &second[split..]].concat();
        assert_eq!(decode_model_batch(&mixed), None, "two seqs");
        let mut trailing = first.clone();
        trailing.push(0);
        assert_eq!(decode_model_batch(&trailing), None, "trailing byte");
        assert_eq!(decode_model_batch(&first[..first.len() - 1]), None, "cut");
        assert_eq!(decode_model_batch(&[]), None, "empty");
        let plain = ModelLedger::from_track(frames)
            .payload(0)
            .expect("plain")
            .to_vec();
        assert_eq!(decode_model_batch(&plain), None, "plain payload");
        // A varint of six bytes, or one above u32, is refused.
        assert_eq!(
            read_varint(&mut [0x80, 0x80, 0x80, 0x80, 0x80, 0x01].as_slice()),
            None
        );
        assert_eq!(
            read_varint(&mut [0xFF, 0xFF, 0xFF, 0xFF, 0x1F].as_slice()),
            None
        );
        let mut out = Vec::new();
        write_varint(&mut out, 300).expect("varint");
        assert_eq!(out, [0xAC, 0x02]);
        assert_eq!(read_varint(&mut out.as_slice()), Some(300));
    }
}
