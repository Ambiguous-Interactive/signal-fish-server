//! Deterministic send schedules.
//!
//! The schedule is a pure function of `(seed, RunConfig)`: identical inputs
//! produce byte-identical intended-send timelines on every host, which is what
//! makes a manifest-replayable run and paired A/B comparisons possible. Every
//! sender starts inside the warm-up window and then walks its period through
//! the measured window. Jittered senders add seed-derived jitter to each send
//! so they do not emit in lockstep. Tick-aligned senders add one seed-derived
//! phase per room, so every sender in a room sends on the same tick.

use crate::config::{micros, ChurnSchedule, RunConfig, SendAlignment};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Which window a scheduled send lands in. Warm-up sends are
/// completeness-checked by the oracle but excluded from the latency
/// histogram, so measurement numbers are never polluted by ramp traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Phase {
    Warmup,
    Measured,
}

/// One scheduled send of one sender: the sequence number and the intended
/// send time in microseconds relative to the run epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScheduledSend {
    pub seq: u64,
    pub intended_us: u64,
    pub phase: Phase,
}

/// The full send plan for one sender.
#[derive(Debug, Clone)]
pub struct SenderPlan {
    /// Peer name (`r{room}p{player}`) — the ledger sender key.
    pub name: String,
    pub room: u32,
    pub player: u32,
    pub sends: SendSchedule,
}

/// A deterministic timeline retained as fixed scalar inputs and churn windows.
/// Indexed access advances SplitMix algebraically; it never walks earlier sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendSchedule {
    warmup_count: u64,
    count: usize,
    warmup_us: u64,
    /// The warm-up message slots: `warmup_count`, or in a batch run the
    /// slots that the warm-up ticks start in.
    warmup_slots: u64,
    /// A batch sender's ticks (#2050); `None` sends one message per slot.
    ticks: Option<TickSlots>,
    period_us: u64,
    initial_state: u64,
    /// Tick-aligned room phase. `Some` replaces the per-send jitter.
    room_phase_us: Option<u64>,
    shifts: Vec<(u64, u64)>,
}

/// The ticks of a batch sender (#2050): the slot of each tick's first message
/// in one cycle of its track, and the track's messages per cycle. Send `seq`
/// goes at the slot of tick `seq` (cycle after cycle), the time that a sender
/// without batches sends that message.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TickSlots {
    starts: std::sync::Arc<[u64]>,
    frames: u64,
}

impl TickSlots {
    fn slot(&self, seq: u64) -> Option<u64> {
        let ticks = u64::try_from(self.starts.len())
            .ok()
            .filter(|ticks| *ticks > 0)?;
        let start = self.starts.get(usize::try_from(seq % ticks).ok()?)?;
        (seq / ticks).checked_mul(self.frames)?.checked_add(*start)
    }
}

impl SendSchedule {
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn first_measured_seq(&self) -> Option<u64> {
        (self.warmup_count < u64::try_from(self.count).expect("validated count"))
            .then_some(self.warmup_count)
    }

    pub fn last(&self) -> Option<ScheduledSend> {
        self.count.checked_sub(1).and_then(|index| self.get(index))
    }

    pub fn get(&self, index: usize) -> Option<ScheduledSend> {
        let mut send = self.unshifted(index)?;
        let shift = self
            .shifts
            .iter()
            .filter(|(at, _)| send.intended_us >= *at)
            .map(|(at, rejoin)| rejoin.saturating_sub(*at))
            .sum::<u64>();
        send.intended_us = send.intended_us.saturating_add(shift);
        Some(send)
    }

    fn unshifted(&self, index: usize) -> Option<ScheduledSend> {
        if index >= self.count {
            return None;
        }
        let seq = u64::try_from(index).expect("validated schedule index");
        let offset = self.room_phase_us.unwrap_or_else(|| {
            let mut state = self
                .initial_state
                .wrapping_add(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seq));
            splitmix64(&mut state) % jitter_bound_micros(self.period_us)
        });
        let slot = match &self.ticks {
            Some(ticks) => ticks.slot(seq)?,
            None => seq,
        };
        // A batch schedule counts its warm-up sends from the same slots, so
        // the slot and the send agree on the phase.
        let (base, phase) = if slot < self.warmup_slots {
            (
                (self.warmup_us / (self.warmup_slots + 1)) * (slot + 1),
                Phase::Warmup,
            )
        } else {
            (
                self.warmup_us + self.period_us * (slot - self.warmup_slots + 1),
                Phase::Measured,
            )
        };
        Some(ScheduledSend {
            seq,
            intended_us: base + offset,
            phase,
        })
    }

    pub fn iter(&self) -> ScheduleIter<'_> {
        ScheduleIter {
            schedule: self,
            next: 0,
            next_shift: 0,
            total_shift: 0,
            ordered_shifts: self.shifts.is_sorted_by_key(|(at, _)| *at),
            #[cfg(test)]
            shift_checks: 0,
        }
    }

    pub fn churn_instants(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.shifts.iter().copied()
    }
}

impl<'a> IntoIterator for &'a SendSchedule {
    type Item = ScheduledSend;
    type IntoIter = ScheduleIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub struct ScheduleIter<'a> {
    schedule: &'a SendSchedule,
    next: usize,
    next_shift: usize,
    total_shift: u64,
    ordered_shifts: bool,
    #[cfg(test)]
    shift_checks: usize,
}
impl ScheduleIter<'_> {
    /// Reuse churn progress for consecutive ledger keys and seek sparse replay keys directly.
    pub fn send_at(&mut self, index: usize) -> Option<ScheduledSend> {
        if index >= self.schedule.len() {
            return None;
        }
        if self.next != index {
            self.next = index;
            self.next_shift = 0;
            self.total_shift = 0;
        }
        self.next()
    }
}

impl Iterator for ScheduleIter<'_> {
    type Item = ScheduledSend;
    fn next(&mut self) -> Option<Self::Item> {
        let mut send = if self.ordered_shifts {
            self.schedule.unshifted(self.next)?
        } else {
            self.schedule.get(self.next)?
        };
        if self.ordered_shifts {
            while let Some(&(at, rejoin)) = self.schedule.shifts.get(self.next_shift) {
                #[cfg(test)]
                {
                    self.shift_checks += 1;
                }
                if at > send.intended_us {
                    break;
                }
                self.total_shift += rejoin.saturating_sub(at);
                self.next_shift += 1;
            }
            send.intended_us = send.intended_us.saturating_add(self.total_shift);
        }
        self.next += 1;
        Some(send)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.schedule.len() - self.next;
        (remaining, Some(remaining))
    }
}
impl ExactSizeIterator for ScheduleIter<'_> {}

impl SenderPlan {
    /// The last intended send, in microseconds (0 when a sender has no
    /// scheduled sends).
    pub fn last_intended_us(&self) -> u64 {
        self.sends.last().map_or(0, |send| send.intended_us)
    }
}

/// One churn cycle: `peers` disconnect at `disconnect_us`, and each peer
/// rejoins at its own staggered instant (`reconnects_us`, inside the cycle's
/// window). A rejoin bumps the peer's incarnation epoch, so the peer's relay
/// stream resumes under a fresh `(epoch, seq)` pair.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChurnCycle {
    pub peers: Vec<String>,
    pub disconnect_us: u64,
    /// Per-peer reconnect instant (the map's keys are exactly `peers`).
    pub reconnects_us: BTreeMap<String, u64>,
}

/// The full churn plan of one run: a pure function of `(seed, RunConfig)`
/// plus the unshifted send plans (the storm must complete inside their
/// span). Deterministic, so a manifest rebuilds it exactly.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChurnPlan {
    pub cycles: Vec<ChurnCycle>,
}

impl ChurnPlan {
    /// Whether this peer is victimized by any cycle.
    #[cfg(test)]
    pub fn victim_instants(&self, peer: &str) -> Vec<(u64, u64)> {
        self.cycles
            .iter()
            .filter(|cycle| cycle.peers.iter().any(|name| name == peer))
            .map(|cycle| {
                (
                    cycle.disconnect_us,
                    cycle
                        .reconnects_us
                        .get(peer)
                        .copied()
                        .unwrap_or(cycle.disconnect_us),
                )
            })
            .collect()
    }
}

/// Build the run shape: the unshifted send plans and the churn plan, with
/// every churn victim's post-disconnect sends shifted by its offline window
/// (a scheduled offline gap is workload shape, not generator lag — the
/// generator-lag bound must stay reserved for real generator faults).
///
/// The churn plan is validated against the unshifted span before any shift
/// is applied: the whole storm (disconnects and reconnects) must complete
/// inside the scheduled-send span, so quiescence always covers every rejoin.
pub fn build_run_shape(config: &RunConfig) -> Result<(Vec<SenderPlan>, ChurnPlan), String> {
    let plans = build_plans(config)?;
    let mut churn = build_churn(config, &plans)?;
    apply_reconnect_delay(config, &mut churn)?;
    apply_churn_shifts(plans, churn)
}

/// Negative-control hook: extend every planned rejoin by the configured delay.
/// The offline gap stays workload shape, so post-disconnect sends shift with it.
/// A delayed rejoin may not pass the peer's next scheduled disconnect.
fn apply_reconnect_delay(config: &RunConfig, churn: &mut ChurnPlan) -> Result<(), String> {
    let Some(delay) = config.reconnect_delay else {
        return Ok(());
    };
    let delay_us = micros(delay);
    if delay_us == 0 {
        return Ok(());
    }
    let mut last_rejoin: BTreeMap<String, u64> = BTreeMap::new();
    for cycle in &mut churn.cycles {
        for (peer, rejoin) in &mut cycle.reconnects_us {
            if let Some(previous) = last_rejoin.get(peer.as_str()) {
                if *previous > cycle.disconnect_us {
                    return Err(format!(
                        "reconnect delay moves peer {peer} rejoin ({previous} µs) past its next \
                         disconnect ({} µs)",
                        cycle.disconnect_us
                    ));
                }
            }
            let delayed = rejoin.saturating_add(delay_us);
            *rejoin = delayed;
            last_rejoin.insert(peer.clone(), delayed);
        }
    }
    Ok(())
}

/// Deterministic churn plan for one run. `None` produces an empty plan; the
/// burst and room-replacement shapes pick their victims and reconnect
/// offsets from seed-derived splitmix64 streams (the same discipline as the
/// send schedule), so identical configs produce identical churn.
fn build_churn(config: &RunConfig, plans: &[SenderPlan]) -> Result<ChurnPlan, String> {
    let span_us = plans
        .iter()
        .map(SenderPlan::last_intended_us)
        .max()
        .unwrap_or(0);
    match config.churn {
        ChurnSchedule::None => Ok(ChurnPlan::default()),
        ChurnSchedule::ReconnectBurst {
            fraction_percent,
            start,
            window,
        } => build_burst_churn(config, plans, span_us, fraction_percent, start, window),
        ChurnSchedule::RoomReplacement {
            fraction_percent,
            start,
            window,
            interval,
        } => build_replacement_churn(
            config,
            plans,
            span_us,
            fraction_percent,
            start,
            window,
            interval,
        ),
    }
}

/// Validate the churn shape fields the two variants share.
fn validate_churn_fraction(fraction_percent: u32) -> Result<(), String> {
    if !(1..=100).contains(&fraction_percent) {
        return Err(format!(
            "churn fraction_percent must be in 1..=100, got {fraction_percent}"
        ));
    }
    Ok(())
}

/// Validate that a churn wave's stagger window fits a span boundary.
fn validate_window_positive(window: Duration) -> Result<(), String> {
    if micros(window) == 0 {
        return Err("churn window must be at least one microsecond".to_string());
    }
    Ok(())
}

/// The reconnect-burst storm: one cycle, seed-chosen peer victims, staggered
/// rejoins inside `[start, start + window)`.
fn build_burst_churn(
    config: &RunConfig,
    plans: &[SenderPlan],
    span_us: u64,
    fraction_percent: u32,
    start: Duration,
    window: Duration,
) -> Result<ChurnPlan, String> {
    validate_churn_fraction(fraction_percent)?;
    validate_window_positive(window)?;
    let storm_end_us = start
        .checked_add(window)
        .map(micros)
        .ok_or_else(|| "churn start + window overflows the run clock".to_string())?;
    if storm_end_us > span_us {
        return Err(format!(
            "the churn storm (start {start:?} + window {window:?}) must complete inside the \
             scheduled-send span ({span_us} µs)"
        ));
    }
    let mut roster: Vec<String> = plans.iter().map(|plan| plan.name.clone()).collect();
    // Seeded Fisher-Yates over the roster; the first `count` names of the
    // shuffled order are the victims.
    let mut state = config.seed ^ 0xC0DE_B0FF;
    for index in (1..roster.len()).rev() {
        let index = u64::try_from(index).unwrap_or(0);
        let swap = usize::try_from(splitmix64(&mut state) % (index + 1)).unwrap_or(0);
        roster.swap(usize::try_from(index).unwrap_or(0), swap);
    }
    let count = victim_count(roster.len(), fraction_percent);
    let mut reconnects_us = BTreeMap::new();
    for victim in &roster[..count] {
        let offset = splitmix64(&mut state) % micros(window);
        reconnects_us.insert(victim.clone(), micros(start) + offset);
    }
    Ok(ChurnPlan {
        cycles: vec![ChurnCycle {
            peers: roster[..count].to_vec(),
            disconnect_us: micros(start),
            reconnects_us,
        }],
    })
}

/// Victim count for a fraction of a roster, rounded up but always inside the
/// roster (a 10% wave over three rooms still replaces one room).
fn victim_count(roster_len: usize, fraction_percent: u32) -> usize {
    roster_len
        .checked_mul(usize::try_from(fraction_percent).unwrap_or(0))
        .map(|product| product.div_ceil(100))
        .unwrap_or(0)
        .clamp(1, roster_len)
}

/// Seed salt for the room-replacement victim stream — distinct from the
/// burst's salt, so the two shapes' draws never share a sub-stream.
const REPLACEMENT_SALT: u64 = 0x5EED_C0DE_0000_0001;

/// The room-replacement schedule: on every wave `start + k * interval`
/// (while the wave fits the scheduled-send span), a seed-chosen fraction of
/// whole ROOMS cycles — every member disconnects at the wave instant and
/// rejoins, staggered inside the window, into the room's next generation
/// (a fresh room code; see `RunConfig::room_code_for_generation`). The
/// rejoin-code computation itself lives with the config; the plan only
/// carries instants, so the oracle sees the same cycle shape as a burst.
fn build_replacement_churn(
    config: &RunConfig,
    plans: &[SenderPlan],
    span_us: u64,
    fraction_percent: u32,
    start: Duration,
    window: Duration,
    interval: Duration,
) -> Result<ChurnPlan, String> {
    validate_churn_fraction(fraction_percent)?;
    validate_window_positive(window)?;
    if micros(window) >= micros(interval) {
        return Err(format!(
            "the replacement window ({window:?}) must stay below the wave interval ({interval:?}) \
             so a room is whole again before the next wave can select it"
        ));
    }
    let wave_start_us =
        |k: u64| -> Option<u64> { micros(start).checked_add(k.checked_mul(micros(interval))?) };
    let first_wave_end = wave_start_us(0)
        .and_then(|at| at.checked_add(micros(window)))
        .ok_or_else(|| "churn start + window overflows the run clock".to_string())?;
    if first_wave_end > span_us {
        return Err(format!(
            "the first replacement wave (start {start:?} + window {window:?}) must complete \
             inside the scheduled-send span ({span_us} µs)"
        ));
    }
    let room_count =
        usize::try_from(config.rooms).map_err(|_| "room count exceeds this host".to_string())?;
    let count = victim_count(room_count, fraction_percent);
    let wave_count = (span_us - first_wave_end) / micros(interval) + 1;
    let replacement_budget = u64::from(config.rooms) * u64::from(RunConfig::MAX_ROOM_GENERATION);
    if wave_count > replacement_budget / u64::try_from(count).expect("victim count fits") {
        return Err("replacement waves exceed the room generation budget".to_string());
    }
    // Every wave fits the span: waves fire while start + k*interval + window
    // stays inside it, so quiescence always covers every rejoin.
    let mut wave_instants = Vec::new();
    let mut k = 0u64;
    while let Some(wave_us) = wave_start_us(k) {
        let Some(wave_end_us) = wave_us.checked_add(micros(window)) else {
            break;
        };
        if wave_end_us > span_us {
            break;
        }
        wave_instants.push(wave_us);
        k += 1;
    }
    let mut members_of_room: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for plan in plans {
        members_of_room
            .entry(plan.room)
            .or_default()
            .push(plan.name.clone());
    }
    let mut state = config.seed ^ REPLACEMENT_SALT;
    let mut cycles = Vec::with_capacity(wave_instants.len());
    let mut replacements_per_room: BTreeMap<u32, u32> = BTreeMap::new();
    for wave_us in wave_instants {
        // Seeded Fisher-Yates over the room indices; the first `count` rooms
        // of the shuffled order are the wave's victims (whole rooms cycle).
        let mut order: Vec<u32> = (0..config.rooms).collect();
        for index in (1..order.len()).rev() {
            let index = u64::try_from(index).unwrap_or(0);
            let swap = usize::try_from(splitmix64(&mut state) % (index + 1)).unwrap_or(0);
            order.swap(usize::try_from(index).unwrap_or(0), swap);
        }
        let mut peers = Vec::new();
        let mut reconnects_us = BTreeMap::new();
        for room in &order[..count] {
            *replacements_per_room.entry(*room).or_default() += 1;
            for member in &members_of_room[room] {
                let offset = splitmix64(&mut state) % micros(window);
                reconnects_us.insert(member.clone(), wave_us + offset);
                peers.push(member.clone());
            }
        }
        cycles.push(ChurnCycle {
            peers,
            disconnect_us: wave_us,
            reconnects_us,
        });
    }
    // A room's deterministic plan may not outgrow its code space: the code
    // space holds one generation per lowercase letter. The cap rides the
    // built plan's per-room victimization count, not the wave count, so a
    // wide, low-fraction campaign (the C3 churn shape) is never refused
    // for a bound no room reaches.
    if let Some((room, replacements)) = replacements_per_room
        .iter()
        .max_by_key(|(_, replacements)| **replacements)
    {
        if *replacements > RunConfig::MAX_ROOM_GENERATION {
            return Err(format!(
                "room {room} is replaced {replacements} times, but a room's code space holds \
                 at most {} generations; lengthen the wave interval or shorten the run",
                RunConfig::MAX_ROOM_GENERATION,
            ));
        }
    }
    Ok(ChurnPlan { cycles })
}

/// Shift every victim's post-disconnect sends by its offline duration. The
/// shift preserves inter-send spacing, so the offered workload (send count
/// and rate) is unchanged — only the timeline moves.
///
/// A send is shifted by a cycle's offline duration exactly when it was
/// originally due at or past that cycle's disconnect instant (the ORIGINAL
/// timeline, not the shifted one: cycle shifts compose, so a send due
/// between two waves must not inherit the second wave's shift just because
/// the first wave moved it). Sends due past every disconnect of their
/// peer's waves absorb the peer's total offline time, which is the shape
/// the C3 churn cells schedule around.
fn apply_churn_shifts(
    mut plans: Vec<SenderPlan>,
    churn: ChurnPlan,
) -> Result<(Vec<SenderPlan>, ChurnPlan), String> {
    let mut shifts: BTreeMap<&str, Vec<(u64, u64)>> = BTreeMap::new();
    for cycle in &churn.cycles {
        let mut seen = BTreeSet::new();
        for peer in &cycle.peers {
            if seen.insert(peer.as_str()) {
                shifts.entry(peer).or_default().push((
                    cycle.disconnect_us,
                    cycle
                        .reconnects_us
                        .get(peer)
                        .copied()
                        .unwrap_or(cycle.disconnect_us),
                ));
            }
        }
    }
    for plan in &mut plans {
        let Some(instants) = shifts.remove(plan.name.as_str()) else {
            continue;
        };
        instants.iter().try_fold(0_u64, |total, (at, rejoin)| {
            total
                .checked_add(rejoin.saturating_sub(*at))
                .ok_or_else(|| "churn shift overflows the run clock".to_string())
        })?;
        plan.sends.shifts = instants;
    }
    drop(shifts);
    Ok((plans, churn))
}

/// splitmix64: a tiny, dependency-free, platform-stable PRNG. The schedule
/// and the game-like payload model (#2058) consume it, so the stream is
/// fixed forever by this file.
pub(crate) fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Per-send offset bound for jitter and room phase: at most one tenth of the
/// send period, so an offset never reorders a sender's own schedule.
fn jitter_bound_micros(period_micros: u64) -> u64 {
    (period_micros / 10).max(1)
}

/// The bound of every send offset of one alignment. A room phase is one
/// offset for each send of the room, so it never reorders a sender's own
/// schedule: `TickSpread` draws it below the whole period.
fn offset_bound_micros(alignment: SendAlignment, period_micros: u64) -> u64 {
    match alignment {
        SendAlignment::TickSpread => period_micros.max(1),
        SendAlignment::Jittered | SendAlignment::TickAligned => jitter_bound_micros(period_micros),
    }
}

/// Seed salt for the tick-aligned room phase stream. It is distinct from the
/// sender and churn salts, so no two streams share draws.
const ROOM_PHASE_SALT: u64 = 0x7A11_C0DE_0000_0001;

/// The tick phases of the rooms of one run, each below `bound`. Room `r`
/// takes `(base + r * stride) mod bound`. The base comes from the seed. The
/// stride is the first value at or above `bound / φ` that is coprime with
/// `bound`, so the first `bound` rooms take distinct phases and every prefix
/// of rooms spreads across the window. Independent draws per room can give
/// every room one phase.
struct RoomPhases {
    base: u64,
    stride: u64,
    bound: u64,
}

impl RoomPhases {
    fn new(seed: u64, bound: u64) -> Self {
        let mut state = seed ^ ROOM_PHASE_SALT;
        let base = splitmix64(&mut state) % bound;
        // 0x9E37_79B9_7F4A_7C15 / 2^64 is 1/φ, so this is below `bound`.
        let golden = (u128::from(bound) * 0x9E37_79B9_7F4A_7C15u128) >> 64;
        let mut stride = u64::try_from(golden).expect("bound / φ fits u64").max(1);
        // `bound - 1` is coprime with `bound`, so the search stops below it.
        while gcd(stride, bound) != 1 {
            stride += 1;
        }
        Self {
            base,
            stride,
            bound,
        }
    }

    fn phase(&self, room: u32) -> u64 {
        let bound = u128::from(self.bound);
        let phase = (u128::from(self.base) + u128::from(self.stride) * u128::from(room)) % bound;
        u64::try_from(phase).expect("a phase is below the u64 bound")
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Build every sender's schedule.
///
/// Warm-up sends are spread across the warm-up window; measured sends start
/// exactly at the window boundary plus one period (plus an offset) and then
/// advance by the period. The offset is per-send jitter derived per sender
/// from the seed, or one room phase for tick-aligned sends, so the stream each
/// sender sees is stable across replays and hosts.
/// The period and send counts of one player's sender.
struct SenderTiming {
    period_us: u64,
    warmup_sends: u64,
    warmup_slots: u64,
    count: usize,
    ticks: Option<TickSlots>,
}

/// Check that `player`'s schedule fits the run clock and this host.
fn sender_timing(
    config: &RunConfig,
    player: u32,
    warmup_micros: u64,
) -> Result<SenderTiming, String> {
    let period = config.period_micros_for(player);
    let warmup_sends = config.warmup_sends_for(player);
    let measured_sends = config.measured_sends_for(player);
    let warmup_slots = config.warmup_slots_for(player);
    // The last send's slot is below the measured slots' end, so the run
    // clock check covers every measured slot.
    let measured_slots = config.measured_slots_for(player);
    let offset_bound = offset_bound_micros(config.send_alignment, period);
    let total = warmup_sends
        .checked_add(measured_sends)
        .ok_or_else(|| "scheduled send count overflows".to_string())?;
    let count =
        usize::try_from(total).map_err(|_| "scheduled send count exceeds this host".to_string())?;
    warmup_slots
        .checked_add(1)
        .ok_or_else(|| "warmup send count overflows".to_string())?;
    if measured_sends > 0 {
        period
            .checked_mul(measured_slots)
            .and_then(|span| warmup_micros.checked_add(span))
            .and_then(|last| last.checked_add(offset_bound - 1))
            .ok_or_else(|| "scheduled send time overflows the run clock".to_string())?;
    } else {
        warmup_micros
            .checked_add(offset_bound - 1)
            .ok_or_else(|| "warmup send time overflows the run clock".to_string())?;
    }
    let ticks = config.ticks_for(player).map(|(ticks, frames)| TickSlots {
        starts: ticks.starts().into(),
        frames,
    });
    Ok(SenderTiming {
        period_us: period,
        warmup_sends,
        warmup_slots,
        count,
        ticks,
    })
}

pub fn build_plans(config: &RunConfig) -> Result<Vec<SenderPlan>, String> {
    // A payload-model run (#2058) ignores the send rate.
    if config.uses_ledger_payloads() {
        if !config.send_rate_per_sender.is_finite() || config.send_rate_per_sender <= 0.0 {
            return Err("send rate must be finite and positive".to_string());
        }
        std::time::Duration::try_from_secs_f64(1.0 / config.send_rate_per_sender)
            .map_err(|_| "send period exceeds the run clock".to_string())?;
    }
    if !(1..=RunConfig::MAX_ROOMS).contains(&config.rooms) {
        return Err(format!(
            "schedule rooms must be in 1..={}",
            RunConfig::MAX_ROOMS
        ));
    }
    if config.players_per_room < 2 {
        return Err("schedule needs at least two players per room".to_string());
    }
    let tick_aligned = config.send_alignment.is_tick();
    if tick_aligned && config.churn != ChurnSchedule::None {
        return Err(
            "tick-aligned sends need churn none: a churn shift moves a victim off its room tick"
                .to_string(),
        );
    }
    if config.warmup.as_micros() > u128::from(u64::MAX)
        || config.duration.as_micros() > u128::from(u64::MAX)
    {
        return Err("schedule duration exceeds the run clock".to_string());
    }
    if tick_aligned && config.frame_payloads() {
        return Err(
            "a payload-model run needs jittered sends: its host and players send at different \
             periods, so a room has no one tick"
                .to_string(),
        );
    }
    let warmup_micros = micros(config.warmup);
    // One timing per player index: every sender has the run's period, or in
    // a payload-model run the period of its role. Jitter and room phase both
    // stay below the alignment's offset bound, so the overflow checks cover
    // the largest offset of each alignment.
    let timings = (0..config.players_per_room)
        .map(|player| sender_timing(config, player, warmup_micros))
        .collect::<Result<Vec<_>, String>>()?;
    let phase_bound = timings.first().map_or(1, |timing| {
        offset_bound_micros(config.send_alignment, timing.period_us)
    });
    if tick_aligned && config.rooms > 1 && phase_bound < 2 {
        let period = config.period_micros();
        let least = if config.send_alignment == SendAlignment::TickSpread {
            2
        } else {
            20
        };
        return Err(format!(
            "tick-aligned rooms need a send period of at least {least} µs (got {period} µs): a \
             shorter period leaves one room phase, so every room shares one tick"
        ));
    }
    let capacity = usize::try_from(u64::from(config.rooms) * u64::from(config.players_per_room))
        .map_err(|_| "peer count exceeds this host".to_string())?;

    let room_phases = RoomPhases::new(config.seed, phase_bound);
    let mut plans = Vec::with_capacity(capacity);
    for room in 0..config.rooms {
        let room_phase_us = tick_aligned.then(|| room_phases.phase(room));
        for (player, timing) in (0..config.players_per_room).zip(&timings) {
            let name = RunConfig::peer_name(room, player);
            // Seed the per-sender stream from the name so renaming a sender
            // (a workload change) re-derives jitter rather than silently
            // reusing another sender's stream.
            let state = config
                .seed
                .wrapping_mul(0x100_0000_01B2)
                .wrapping_add(name.len() as u64)
                ^ name
                    .bytes()
                    .enumerate()
                    .map(|(index, byte)| (byte as u64).wrapping_mul(1 + index as u64))
                    .fold(config.seed, u64::wrapping_add);
            let sends = SendSchedule {
                warmup_count: timing.warmup_sends,
                count: timing.count,
                warmup_us: warmup_micros,
                warmup_slots: timing.warmup_slots,
                ticks: timing.ticks.clone(),
                period_us: timing.period_us,
                initial_state: state,
                room_phase_us,
                shifts: Vec::new(),
            };
            plans.push(SenderPlan {
                name,
                room,
                player,
                sends,
            });
        }
    }
    Ok(plans)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2050: a batch sender sends tick `j` at the slot of the tick's first
    /// message, so it sends each message when a sender without batches does
    /// (within the jitter), in the same phase, cycle after cycle. Only the
    /// frames differ.
    #[test]
    fn a_batch_sender_sends_each_tick_at_its_first_message_slot() {
        let directory = tempfile::tempdir().expect("capture directory");
        let capture = directory.path().join("capture.jsonl");
        // Ticks of 3, 1 and 2 frames; each frame is a head and "aaa".
        let times = [0_u64, 500, 1_000, 100_000, 200_000, 200_500];
        let lines: Vec<String> = times
            .iter()
            .map(|at| {
                let at_us = 1_000_000 + at;
                format!(
                    r#"{{"t":{}.{:06},"conn":2,"dir":"c2s","op":"binary","hex":"01000000000000004d565335616161"}}"#,
                    at_us / 1_000_000,
                    at_us % 1_000_000
                )
            })
            .collect();
        std::fs::write(&capture, lines.join("\n")).expect("capture");
        let batch = crate::corpus::load(&capture, &[], Some(crate::corpus::TICK_GAP_US))
            .expect("load ticks");
        let plain = crate::corpus::load(&capture, &[], None).expect("load without ticks");
        let sizes = &batch.spec.tracks[0].ticks.as_ref().expect("ticks").sizes;
        assert_eq!(sizes, &[3, 1, 2]);
        let starts = [0_u64, 3, 4];
        let mut config = crate::scenario_config(crate::config::Encoding::V3Compact);
        config.rooms = 2;
        config.players_per_room = 2;
        config.warmup = Duration::from_millis(500);
        config.duration = Duration::from_secs(2);
        config.payload_corpus = Some(plain.spec.clone());
        let unbatched = build_plans(&config).expect("plans");
        config.payload_corpus = Some(batch.spec.clone());
        let batched = build_plans(&config).expect("batch plans");
        let period = config.period_micros_for(0);
        assert_eq!(period, 200_500 / 5);
        for (with, without) in batched.iter().zip(&unbatched) {
            let sends: Vec<_> = with.sends.iter().collect();
            let plain_sends: Vec<_> = without.sends.iter().collect();
            // One send per tick whose first message the plain sender sends.
            let firsts = plain_sends
                .iter()
                .filter(|send| starts.contains(&(send.seq % 6)))
                .count();
            assert_eq!(sends.len(), firsts, "{}", with.name);
            assert!(sends.len() > 3, "the ticks must wrap");
            let warmup = sends
                .iter()
                .filter(|send| send.phase == Phase::Warmup)
                .count();
            assert_eq!(
                crate::config::count_u64(warmup),
                config.warmup_sends_for(with.player)
            );
            assert_eq!(
                crate::config::count_u64(sends.len()),
                config.warmup_sends_for(with.player) + config.measured_sends_for(with.player)
            );
            for send in &sends {
                let tick = usize::try_from(send.seq % 3).expect("tick");
                let slot = send.seq / 3 * 6 + starts[tick];
                let first = plain_sends[usize::try_from(slot).expect("slot")];
                assert_eq!(send.phase, first.phase, "{} seq {}", with.name, send.seq);
                assert!(
                    send.intended_us.abs_diff(first.intended_us) < jitter_bound_micros(period),
                    "{} seq {}: {} against {}",
                    with.name,
                    send.seq,
                    send.intended_us,
                    first.intended_us
                );
            }
        }
    }

    #[test]
    fn indexed_churn_shifts_match_cycle_scans_with_repeated_and_missing_peers() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.rooms = 2;
        config.players_per_room = 3;
        let plans = build_plans(&config).unwrap();
        let churn = ChurnPlan {
            cycles: vec![
                ChurnCycle {
                    peers: vec!["r0p0".into(), "r0p0".into(), "unknown".into()],
                    disconnect_us: 400_000,
                    reconnects_us: BTreeMap::from([("r0p0".into(), 600_000)]),
                },
                ChurnCycle {
                    peers: vec!["r0p0".into(), "r1p1".into()],
                    disconnect_us: 100_000,
                    reconnects_us: BTreeMap::from([("r1p1".into(), 300_000)]),
                },
            ],
        };
        let expected: Vec<_> = plans
            .iter()
            .map(|plan| {
                let instants = churn.victim_instants(&plan.name);
                plan.sends
                    .iter()
                    .map(|mut send| {
                        send.intended_us = send.intended_us.saturating_add(
                            instants
                                .iter()
                                .filter(|(at, _)| send.intended_us >= *at)
                                .map(|(at, rejoin)| rejoin.saturating_sub(*at))
                                .sum::<u64>(),
                        );
                        send
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let serialized_churn = serde_json::to_vec(&churn).unwrap();
        let (shifted, churn) = apply_churn_shifts(plans, churn).unwrap();
        assert_eq!(serde_json::to_vec(&churn).unwrap(), serialized_churn);
        for (plan, expected) in shifted.iter().zip(expected) {
            assert_eq!(
                plan.sends.iter().collect::<Vec<_>>(),
                expected,
                "{}",
                plan.name
            );
        }
    }

    #[test]
    #[ignore = "isolated churn construction profile; run in a fresh process"]
    fn generator_churn_construction_profile() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.rooms = std::env::var("CAPACITY_CHURN_PROBE_ROOMS")
            .unwrap_or_else(|_| "64".into())
            .parse()
            .unwrap();
        config.players_per_room = 16;
        config.send_rate_per_sender = 60.0;
        config.warmup = Duration::from_secs(120);
        config.duration = Duration::from_secs(600);
        config.churn = ChurnSchedule::RoomReplacement {
            fraction_percent: 100,
            start: Duration::from_secs(10),
            window: Duration::from_secs(1),
            interval: Duration::from_secs(30),
        };
        let started = std::time::Instant::now();
        let (plans, churn) = build_run_shape(&config).unwrap();
        let elapsed = started.elapsed();
        let mut checksum = 0_u64;
        for plan in &plans {
            for index in [0, plan.sends.len() / 2, plan.sends.len() - 1] {
                let send = plan.sends.get(index).unwrap();
                checksum = checksum.rotate_left(7).wrapping_add(send.intended_us);
            }
        }
        println!(
            "CHURN_CONSTRUCTION_PROFILE {}",
            serde_json::json!({
                "rooms": config.rooms, "senders": plans.len(), "cycles": churn.cycles.len(),
                "planned_sends": plans.iter().map(|plan| plan.sends.len()).sum::<usize>(),
                "checksum": checksum, "elapsed_us": elapsed.as_micros(),
                "churn_json_bytes": serde_json::to_vec(&churn).unwrap().len(),
            })
        );
        std::hint::black_box((plans, churn));
    }
    fn frozen_eager_sends(config: &RunConfig) -> Vec<Vec<ScheduledSend>> {
        let period = config.period_micros();
        let warmup_sends = config.warmup_sends_per_sender();
        let measured_sends = config.measured_sends_per_sender();
        let warmup_micros = micros(config.warmup);
        let jitter_bound = jitter_bound_micros(period);
        let capacity =
            usize::try_from(u64::from(config.rooms) * u64::from(config.players_per_room))
                .unwrap_or(0);

        let mut plans = Vec::with_capacity(capacity);
        for room in 0..config.rooms {
            for player in 0..config.players_per_room {
                let name = RunConfig::peer_name(room, player);
                // Seed the per-sender stream from the name so renaming a sender
                // (a workload change) re-derives jitter rather than silently
                // reusing another sender's stream.
                let mut state = config
                    .seed
                    .wrapping_mul(0x100_0000_01B2)
                    .wrapping_add(name.len() as u64)
                    ^ name
                        .bytes()
                        .enumerate()
                        .map(|(index, byte)| (byte as u64).wrapping_mul(1 + index as u64))
                        .fold(config.seed, u64::wrapping_add);
                let mut sends =
                    Vec::with_capacity(usize::try_from(warmup_sends + measured_sends).unwrap_or(0));
                for index in 0..warmup_sends {
                    let slot = warmup_micros / (warmup_sends + 1);
                    let intended = slot * (index + 1) + splitmix64(&mut state) % jitter_bound;
                    sends.push(ScheduledSend {
                        seq: index,
                        intended_us: intended,
                        phase: Phase::Warmup,
                    });
                }
                for index in 0..measured_sends {
                    let intended = warmup_micros
                        + period * (index + 1)
                        + splitmix64(&mut state) % jitter_bound;
                    sends.push(ScheduledSend {
                        seq: warmup_sends + index,
                        intended_us: intended,
                        phase: Phase::Measured,
                    });
                }
                plans.push(sends);
            }
        }
        plans
    }

    #[test]
    fn indexed_schedule_matches_frozen_eager_timeline_and_churn() {
        for seed in [0, 1, u64::MAX] {
            for (warmup_us, duration_us, rate) in [
                (0, 0, 20.0),
                (1, 49999, 20.0),
                (123456, 234567, 30.0),
                (20, 13, 1_000_000.0),
                (200000, 1000000, 20.0),
            ] {
                let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
                config.seed = seed;
                config.rooms = 2;
                config.players_per_room = 3;
                config.warmup = Duration::from_micros(warmup_us);
                config.duration = Duration::from_micros(duration_us);
                config.send_rate_per_sender = rate;
                let mut shapes = vec![ChurnSchedule::None];
                if duration_us == 1000000 {
                    shapes.push(ChurnSchedule::ReconnectBurst {
                        fraction_percent: 50,
                        start: Duration::from_millis(400),
                        window: Duration::from_millis(150),
                    });
                    shapes.push(ChurnSchedule::RoomReplacement {
                        fraction_percent: 100,
                        start: Duration::from_millis(400),
                        window: Duration::from_millis(150),
                        interval: Duration::from_millis(300),
                    });
                }
                for shape in shapes {
                    config.churn = shape;
                    let expected = frozen_eager_sends(&config);
                    let (plans, churn) = build_run_shape(&config).expect("valid shape");
                    for (plan, mut expected) in plans.iter().zip(expected) {
                        let shifts = churn.victim_instants(&plan.name);
                        assert_eq!(plan.sends.churn_instants().collect::<Vec<_>>(), shifts);
                        for send in &mut expected {
                            let original = send.intended_us;
                            send.intended_us = original.saturating_add(
                                shifts
                                    .iter()
                                    .filter(|(at, _)| original >= *at)
                                    .map(|(at, reconnect)| reconnect.saturating_sub(*at))
                                    .sum(),
                            );
                        }
                        assert_eq!(plan.sends.iter().collect::<Vec<_>>(), expected);
                        assert_eq!(plan.sends.last(), expected.last().copied());
                        assert_eq!(
                            plan.sends.first_measured_seq(),
                            expected
                                .iter()
                                .find(|send| send.phase == Phase::Measured)
                                .map(|send| send.seq)
                        );
                        for index in (0..expected.len()).rev() {
                            assert_eq!(plan.sends.get(index), Some(expected[index]));
                        }
                        assert_eq!(plan.sends.get(expected.len()), None);
                        assert_eq!(plan.sends.get(usize::MAX), None);
                        assert_eq!(plan.sends.clone().iter().collect::<Vec<_>>(), expected);
                        let mut one = plan.sends.iter();
                        let mut two = plan.sends.iter();
                        assert_eq!(one.next(), two.next());
                        one.next();
                        assert_eq!(two.next(), expected.get(1).copied());
                        assert_eq!(one.len(), expected.len().saturating_sub(2));
                    }
                }
            }
        }
    }

    #[test]
    fn schedule_iterator_checks_each_churn_boundary_once_per_pass() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.warmup = Duration::from_millis(100);
        config.duration = Duration::from_secs(1);
        config.send_rate_per_sender = 100.0;
        let mut plans = build_plans(&config).unwrap();
        for instants in [
            vec![],
            vec![(0, 100_000)],
            vec![
                (100_000, 300_000),
                (100_000, 150_000),
                (200_000, 199_999),
                (900_000, 950_000),
                (u64::MAX, u64::MAX),
            ],
            vec![(900_000, 950_000), (100_000, 300_000)],
        ] {
            let schedule = &mut plans[0].sends;
            schedule.shifts = instants;
            let expected: Vec<_> = (0..schedule.len())
                .map(|index| schedule.get(index).unwrap())
                .collect();
            let mut iter = schedule.iter();
            assert_eq!(iter.len(), expected.len());
            for (position, expected) in expected.iter().enumerate() {
                assert_eq!(iter.next(), Some(*expected));
                assert_eq!(iter.len(), schedule.len() - position - 1);
            }
            assert_eq!(iter.next(), None);
            assert_eq!(iter.next(), None);
            assert_eq!(iter.len(), 0);
            if iter.ordered_shifts {
                assert!(iter.shift_checks <= schedule.len() + schedule.shifts.len());
            }
            assert_eq!(schedule.iter().collect::<Vec<_>>(), expected);
        }
    }

    /// #636/#775: sequential validation visits each boundary once without per-send storage.
    #[test]
    fn schedule_cursor_reuses_boundaries_and_preserves_sparse_duplicate_and_invalid_keys() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.duration = Duration::from_secs(2);
        config.send_rate_per_sender = 100.0;
        let mut plans = build_plans(&config).unwrap();
        for shifts in [
            vec![],
            vec![
                (0, 0),
                (100_000, 250_000),
                (100_000, 200_000),
                (900_000, 800_000),
                (u64::MAX, u64::MAX),
            ],
            vec![(900_000, 950_000), (100_000, 300_000)],
        ] {
            let schedule = &mut plans[0].sends;
            schedule.shifts = shifts;
            let mut cursor = schedule.iter();
            for index in 0..schedule.len() {
                assert_eq!(cursor.send_at(index), schedule.get(index));
            }
            if cursor.ordered_shifts {
                assert!(cursor.shift_checks <= schedule.len() + schedule.shifts.len());
            }
            for index in [
                0,
                0,
                1,
                7,
                7,
                8,
                schedule.len() - 1,
                schedule.len(),
                usize::MAX,
                3,
                4,
                0,
            ] {
                assert_eq!(cursor.send_at(index), schedule.get(index), "index={index}");
                assert_eq!(cursor.len(), schedule.len() - cursor.next);
            }
        }
    }

    #[test]
    #[ignore = "isolated schedule iteration profile"]
    fn generator_schedule_iteration_profile() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.warmup = Duration::from_secs(120);
        config.duration = Duration::from_secs(600);
        config.send_rate_per_sender = 1_000.0;
        let mut plans = build_plans(&config).unwrap();
        let schedule = &mut plans[0].sends;
        schedule.shifts = (1..=26)
            .map(|wave| (wave * 20_000_000, wave * 20_000_000 + 100_000))
            .collect();
        let expected_digest = (0..schedule.len()).fold(0_u64, |sum, index| {
            sum.wrapping_add(schedule.get(index).unwrap().intended_us)
        });
        for attempt in 0..4 {
            for indexed in [attempt % 2 == 0, attempt % 2 != 0] {
                let start = std::time::Instant::now();
                let mut digest = 0_u64;
                if indexed {
                    for index in 0..schedule.len() {
                        let send = std::hint::black_box(schedule.get(index).unwrap());
                        digest = digest.wrapping_add(send.intended_us);
                    }
                } else {
                    for send in std::hint::black_box(schedule.iter()) {
                        digest = digest.wrapping_add(std::hint::black_box(send).intended_us);
                    }
                }
                assert_eq!(digest, expected_digest);
                println!("schedule-iteration attempt={attempt} indexed={indexed} sends={} windows={} elapsed_us={} digest={digest}", schedule.len(), schedule.shifts.len(), start.elapsed().as_micros());
            }
        }
    }

    /// #1925: game traffic sends on a shared room tick. Send k of every sender
    /// in a room is due at the same instant: its unjittered base plus one
    /// seed-derived room phase below a tenth of the period. Rooms do not
    /// share one global tick.
    #[test]
    fn tick_aligned_senders_in_a_room_share_each_intended_instant() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.rooms = 8;
        config.players_per_room = 4;
        config.send_rate_per_sender = 60.0;
        config.send_alignment = crate::config::SendAlignment::TickAligned;
        let period = config.period_micros();
        let warmup_sends = config.warmup_sends_per_sender();
        let warmup_us = micros(config.warmup);
        let base_us = |seq: u64| {
            if seq < warmup_sends {
                warmup_us / (warmup_sends + 1) * (seq + 1)
            } else {
                warmup_us + period * (seq - warmup_sends + 1)
            }
        };
        let plans = build_plans(&config).expect("aligned plans");
        let mut phases = BTreeSet::new();
        for room in 0..config.rooms {
            let members: Vec<_> = plans.iter().filter(|plan| plan.room == room).collect();
            assert_eq!(members.len(), 4);
            let leader: Vec<_> = members[0].sends.iter().collect();
            assert!(crate::config::count_u64(leader.len()) > warmup_sends);
            for member in &members[1..] {
                assert_eq!(
                    member.sends.iter().collect::<Vec<_>>(),
                    leader,
                    "{} must share the room tick of {}",
                    member.name,
                    members[0].name
                );
            }
            let phase = leader[0].intended_us - base_us(0);
            assert!(phase < period / 10, "room {room} phase {phase} µs");
            for send in &leader {
                assert_eq!(send.intended_us, base_us(send.seq) + phase, "{send:?}");
            }
            phases.insert(phase);
        }
        assert_eq!(phases.len(), 8, "every room needs its own tick: {phases:?}");
        config.churn = ChurnSchedule::reconnect_burst_default();
        assert!(build_run_shape(&config)
            .expect_err("a churn shift would move a victim off its room tick")
            .contains("tick-aligned"));
        // A 19 µs period leaves one phase; 20 µs leaves two. One room needs none.
        config.churn = ChurnSchedule::None;
        config.warmup = Duration::ZERO;
        config.duration = Duration::from_millis(1);
        for (rate, rooms, accepted) in [
            (1_000_000.0 / 19.0, 2, false),
            (1_000_000.0 / 19.0, 1, true),
            (50_000.0, 2, true),
        ] {
            config.send_rate_per_sender = rate;
            config.rooms = rooms;
            let result = build_plans(&config);
            assert_eq!(result.is_ok(), accepted, "{rate} Hz, {rooms} rooms");
            if let Err(error) = result {
                assert!(error.contains("one room phase"), "{error}");
            }
        }
        // With two phases, the two rooms take both for every seed.
        config.rooms = 2;
        for seed in 0..32 {
            config.seed = seed;
            let plans = build_plans(&config).expect("two-phase plans");
            let first = |room| {
                plans
                    .iter()
                    .find(|plan| plan.room == room)
                    .and_then(|plan| plan.sends.iter().next())
                    .map(|send| send.intended_us)
            };
            assert_ne!(first(0), first(1), "seed {seed}: rooms share one tick");
        }
    }

    /// #2016: `TickSpread` keeps the senders of a room on one tick, and draws
    /// the room phases below the whole period. At 1 Hz the rooms' ticks then
    /// cover the second instead of its first 100 ms. `TickAligned` keeps its
    /// phases below a tenth of the period.
    #[test]
    fn tick_spread_room_phases_span_the_whole_period() {
        use crate::config::SendAlignment;
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.rooms = 40;
        config.players_per_room = 8;
        config.send_rate_per_sender = 1.0;
        config.warmup = Duration::from_secs(2);
        config.duration = Duration::from_secs(3);
        let period = config.period_micros();
        let warmup_sends = config.warmup_sends_per_sender();
        let warmup_us = micros(config.warmup);
        let base_us = |seq: u64| {
            if seq < warmup_sends {
                warmup_us / (warmup_sends + 1) * (seq + 1)
            } else {
                warmup_us + period * (seq - warmup_sends + 1)
            }
        };
        let phases_of = |config: &RunConfig| -> Vec<u64> {
            let plans = build_plans(config).expect("tick plans");
            (0..config.rooms)
                .map(|room| {
                    let members: Vec<_> = plans.iter().filter(|plan| plan.room == room).collect();
                    let leader: Vec<_> = members[0].sends.iter().collect();
                    assert!(crate::config::count_u64(leader.len()) > warmup_sends);
                    for member in &members[1..] {
                        assert_eq!(member.sends.iter().collect::<Vec<_>>(), leader);
                    }
                    let phase = leader[0].intended_us - base_us(0);
                    for send in &leader {
                        assert_eq!(send.intended_us, base_us(send.seq) + phase, "{send:?}");
                    }
                    phase
                })
                .collect()
        };
        for seed in 0..8 {
            config.seed = seed;
            config.send_alignment = SendAlignment::TickAligned;
            assert!(phases_of(&config).iter().all(|&phase| phase < period / 10));
            config.send_alignment = SendAlignment::TickSpread;
            let mut phases = phases_of(&config);
            phases.sort_unstable();
            phases.dedup();
            assert_eq!(phases.len(), 40, "seed {seed}: rooms share a tick");
            let (first, last) = (phases[0], phases[phases.len() - 1]);
            assert!(last < period, "seed {seed}: phase {last} µs");
            // Golden-ratio steps leave no gap wider than about 2.6 / rooms of
            // the period (the three-gap theorem).
            let widest = phases
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .chain([period - last + first])
                .max()
                .expect("40 phases");
            assert!(
                widest * 40 <= period * 3,
                "seed {seed}: widest gap {widest} µs"
            );
        }
        config.churn = ChurnSchedule::reconnect_burst_default();
        assert!(build_run_shape(&config)
            .expect_err("a churn shift would move a victim off its room tick")
            .contains("tick-aligned"));
        // A 1 µs period leaves one phase; 2 µs leaves two.
        config.churn = ChurnSchedule::None;
        config.warmup = Duration::ZERO;
        config.duration = Duration::from_millis(1);
        config.rooms = 2;
        for (rate, accepted) in [(1_000_000.0, false), (500_000.0, true)] {
            config.send_rate_per_sender = rate;
            let result = build_plans(&config);
            assert_eq!(result.is_ok(), accepted, "{rate} Hz");
            if let Err(error) = result {
                assert!(error.contains("at least 2 µs"), "{error}");
            }
        }
    }

    /// The first `bound` rooms take distinct phases below the bound for every
    /// seed. At 60 Hz and 30 Hz, rooms 0 and 1 are at least a quarter of the
    /// window apart.
    #[test]
    fn room_phases_are_distinct_for_up_to_bound_rooms() {
        for bound in [1, 2, 3, 4, 6, 10, 12, 997, 1_666, 3_333] {
            for seed in 0..16 {
                let phases = RoomPhases::new(seed, bound);
                let rooms = u32::try_from(bound.min(999)).expect("rooms fit u32");
                let distinct: BTreeSet<_> = (0..rooms).map(|room| phases.phase(room)).collect();
                assert_eq!(
                    crate::config::count_u64(distinct.len()),
                    u64::from(rooms),
                    "bound {bound}, seed {seed}"
                );
                assert!(distinct.iter().all(|&phase| phase < bound));
            }
        }
        for bound in [1_666, 3_333] {
            let phases = RoomPhases::new(1, bound);
            let gap = phases.phase(1).abs_diff(phases.phase(0));
            assert!(
                gap.min(bound - gap) * 4 >= bound,
                "bound {bound}: gap {gap}"
            );
        }
    }

    #[test]
    fn upper_c3_schedule_retains_no_per_send_storage() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.rooms = 999;
        config.players_per_room = 16;
        config.warmup = Duration::from_secs(120);
        config.duration = Duration::from_secs(600);
        config.send_rate_per_sender = 60.0;
        let (plans, _) = build_run_shape(&config).expect("upper shape without eager sends");
        assert_eq!(plans.len(), 15984);
        let count = config.warmup_sends_per_sender() + config.measured_sends_per_sender();
        for plan in plans {
            assert_eq!(u64::try_from(plan.sends.len()).expect("count"), count);
            assert_eq!(plan.sends.shifts.capacity(), 0);
            assert_eq!(plan.sends.last().expect("last").seq, count - 1);
        }
    }

    #[test]
    fn unrepresentable_schedules_and_impossible_wave_counts_are_refused() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::MIN_POSITIVE] {
            config.send_rate_per_sender = rate;
            assert!(build_run_shape(&config).is_err());
        }
        config.send_rate_per_sender = 20.0;
        for (rooms, players) in [(0, 2), (RunConfig::MAX_ROOMS + 1, 2), (1, 0), (1, 1)] {
            config.rooms = rooms;
            config.players_per_room = players;
            assert!(build_run_shape(&config).is_err());
        }
        config.rooms = 1;
        config.players_per_room = 2;
        for shape in [
            ChurnSchedule::ReconnectBurst {
                fraction_percent: 100,
                start: Duration::from_millis(300),
                window: Duration::from_nanos(1),
            },
            ChurnSchedule::RoomReplacement {
                fraction_percent: 100,
                start: Duration::from_millis(300),
                window: Duration::from_nanos(1),
                interval: Duration::from_millis(100),
            },
        ] {
            config.churn = shape;
            assert!(build_run_shape(&config).is_err());
        }
        config.churn = ChurnSchedule::None;
        config.duration = Duration::from_secs(u64::MAX);
        assert!(build_run_shape(&config).is_err());
        config.duration = Duration::from_secs(1);
        config.send_rate_per_sender = 1_000_000.0;
        config.warmup = Duration::from_micros(u64::MAX);
        config.duration = Duration::from_micros(1);
        assert!(build_run_shape(&config).is_err());
        config.warmup = Duration::ZERO;
        config.duration = Duration::from_micros(u64::MAX);
        config.churn = ChurnSchedule::RoomReplacement {
            fraction_percent: 100,
            start: Duration::from_micros(1),
            window: Duration::from_micros(1),
            interval: Duration::from_micros(2),
        };
        assert!(build_run_shape(&config).is_err());
    }

    #[test]
    fn reconnect_delay_rejects_a_rejoin_past_the_peers_next_disconnect() {
        let mut config = crate::scenario_config(crate::config::Encoding::V3Json);
        config.rooms = 1;
        config.players_per_room = 2;
        config.warmup = Duration::from_millis(100);
        config.duration = Duration::from_secs(1);
        config.churn = ChurnSchedule::RoomReplacement {
            fraction_percent: 100,
            start: Duration::from_millis(200),
            window: Duration::from_millis(50),
            interval: Duration::from_millis(500),
        };
        config.reconnect_delay = Some(Duration::from_secs(8));
        let error = build_run_shape(&config).unwrap_err();
        assert!(
            error.contains("past its next disconnect"),
            "two waves plus an 8 s delay must be rejected: {error}"
        );
    }
}
