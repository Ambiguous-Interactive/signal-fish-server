//! A local-only corpus replay (#2058).
//!
//! `CAPACITY_RUNNER_PAYLOAD_CORPUS=<path>` replays the binary game-data
//! messages of a captured session instead of model frames. The capture is a
//! JSONL file with one WebSocket message per line: `t` (seconds), `conn` (an
//! integer), `dir` (`c2s` or `s2c`), `op` (`binary`, `text`, ...) and, for a
//! binary message, `hex`. The replay takes the `c2s` binary messages. Each
//! captured connection is one track, in the order of its first message.
//! Runner player `p` replays track `p % tracks`, in order and from the start
//! again at its end, at the track's mean rate.
//!
//! A message must hold an 8-byte prefix and a 4-byte tag of ASCII letters
//! and digits, as the model's frames do: the send sequence goes over the
//! prefix (see [`crate::game_model::ModelLedger`]). The replay skips the
//! messages whose tag the run excludes, for example a capture's test-only
//! diagnostics frames. It also skips a message with no such tag and counts
//! it; a capture in which more than 1% of the messages have no tag is
//! refused, as it does not hold frames.
//!
//! Captures hold real game sessions. They stay outside the repository, and
//! CI never uses one: the tests here use small synthetic captures.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The smallest message: the prefix and the tag.
const MIN_FRAME_BYTES: usize = 12;

/// The most messages with no frame tag that a capture can hold, per 100
/// client binary messages.
const MAX_UNTAGGED_PERCENT: u64 = 1;

/// The largest capture gap between two messages of one engine tick in a
/// per-tick batch run (#2050). The #2051 corpora send 1.76 messages per
/// 2 ms burst, which is one engine tick.
pub const TICK_GAP_US: u64 = 2_000;

/// The most messages in one batch frame (docs/protocol.md, Batches).
pub const MAX_TICK_MESSAGES: usize = 4_096;

/// The largest batch body of one tick: the server's default inbound limit
/// (`security.max_message_size`, 64 KiB, when no game-data cap is set) less
/// the codec margin of the SDK rules (docs/protocol.md: build a batch only
/// when its decoded size is at most `limit - (limit / 256 + 128)`). A tick
/// closes before it would pass that size, as an SDK flushes its batch.
pub const MAX_TICK_BYTES: usize = 65_536 - (65_536 / 256 + 128);

/// The facts of one track that the run config records.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackSpec {
    pub frames: u64,
    pub bytes: u64,
    pub max_frame_bytes: u64,
    /// The mean period of the track: its span over its frame gaps.
    pub period_us: u64,
    /// The track's ticks in a per-tick batch run (#2050); `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticks: Option<TickSpec>,
}

/// The ticks of one track in a per-tick batch run (#2050): each tick is the
/// consecutive messages whose capture gaps are at most the corpus's
/// `tick_gap_us`, up to [`MAX_TICK_MESSAGES`]. A sender sends one tick per
/// send, as one batch frame, at the time a run without batches sends the
/// tick's first message: so both runs send the same messages at the same
/// times, and only the frames differ.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TickSpec {
    pub ticks: u64,
    pub max_tick_messages: u64,
    /// The largest batch body of a tick: each message as a varint length
    /// and one MessagePack `bin` value.
    pub max_tick_bytes: u64,
    /// The messages of each tick, in track order. Replay rebuilds the send
    /// times from them without the capture.
    pub sizes: Vec<u16>,
}

impl TickSpec {
    /// The first message of each tick, as an index into the track.
    pub fn starts(&self) -> Vec<u64> {
        self.sizes
            .iter()
            .scan(0_u64, |start, size| {
                let first = *start;
                *start = start.saturating_add(u64::from(*size));
                Some(first)
            })
            .collect()
    }

    /// The sends whose tick starts below message slot `slots` of a sender
    /// that replays a track of `frames` messages from its start, cycle
    /// after cycle.
    pub fn sends_below(&self, frames: u64, slots: u64) -> u64 {
        if frames == 0 {
            return 0;
        }
        let rest = slots % frames;
        let partial = self
            .starts()
            .iter()
            .take_while(|start| **start < rest)
            .count();
        (slots / frames)
            .saturating_mul(self.ticks)
            .saturating_add(u64::try_from(partial).unwrap_or(u64::MAX))
    }

    /// Whether the sizes describe `frames` messages in `ticks` ticks of at
    /// most [`MAX_TICK_MESSAGES`] and `max_tick_messages` each.
    fn matches(&self, frames: u64) -> bool {
        let sum = self
            .sizes
            .iter()
            .try_fold(0_u64, |total, size| total.checked_add(u64::from(*size)));
        let max = self.sizes.iter().copied().max().map(u64::from);
        u64::try_from(self.sizes.len()).ok() == Some(self.ticks)
            && self.ticks > 0
            && self
                .sizes
                .iter()
                .all(|size| *size > 0 && usize::from(*size) <= MAX_TICK_MESSAGES)
            && sum == Some(frames)
            && max == Some(self.max_tick_messages)
    }
}

impl TrackSpec {
    /// The largest payload of one send: a tick's batch body in a batch run,
    /// else one frame.
    pub fn max_send_bytes(&self) -> u64 {
        self.ticks
            .as_ref()
            .map_or(self.max_frame_bytes, |ticks| ticks.max_tick_bytes)
    }
}

/// The capture that a run replays, as its config records it. Replay rebuilds
/// the schedule from the tracks' periods (and in a batch run their tick
/// sizes) without the file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CorpusSpec {
    pub path: PathBuf,
    pub sha256: String,
    /// The tags whose messages the replay skips.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_tags: Vec<String>,
    /// The client binary messages that the replay skips because they have
    /// no frame tag.
    #[serde(default)]
    pub untagged_messages: u64,
    /// The tick gap of a per-tick batch run (#2050, [`TICK_GAP_US`]); `None`
    /// when each message is its own send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_gap_us: Option<u64>,
    pub tracks: Vec<TrackSpec>,
}

impl CorpusSpec {
    /// Refuse a recorded spec that no capture can produce: a replayed
    /// manifest can hold any spec, and the schedule needs a track with
    /// frames for every player.
    pub fn validate(&self) -> Result<(), String> {
        if self.tracks.is_empty() {
            return Err(format!(
                "payload corpus {} has no tracks",
                self.path.display()
            ));
        }
        if let Some(index) = self.tracks.iter().position(|track| track.frames == 0) {
            return Err(format!(
                "payload corpus {} track {index} has no frames",
                self.path.display()
            ));
        }
        // A batch run's tracks all have ticks, and other runs' none.
        if let Some(index) = self.tracks.iter().position(|track| {
            track.ticks.is_some() != self.tick_gap_us.is_some()
                || track
                    .ticks
                    .as_ref()
                    .is_some_and(|ticks| !ticks.matches(track.frames))
        }) {
            return Err(format!(
                "payload corpus {} track {index} does not match the tick gap {:?}",
                self.path.display(),
                self.tick_gap_us
            ));
        }
        Ok(())
    }

    /// The track of runner player `player`.
    pub fn track_of(&self, player: u32) -> Option<&TrackSpec> {
        let index = usize::try_from(player).ok()? % self.tracks.len().max(1);
        self.tracks.get(index)
    }

    /// The payload memory of one room of `players` for the run's admission
    /// check: each sender holds one send of its track (a frame, or in a
    /// batch run a tick). The tracks themselves are loaded once per run.
    pub fn room_payload_bytes(&self, players: u32) -> Option<u64> {
        (0..players).try_fold(0_u64, |total, player| {
            total.checked_add(self.track_of(player)?.max_send_bytes())
        })
    }

    /// The bytes of every track, which the run holds once.
    pub fn total_bytes(&self) -> Option<u64> {
        self.tracks
            .iter()
            .try_fold(0_u64, |total, track| total.checked_add(track.bytes))
    }
}

/// The frames of one track, shared by every sender that replays it.
pub type Track = Arc<[Box<[u8]>]>;

/// The ticks of one track in a batch run (#2050): for each tick, the range
/// of its frames in the track.
pub type Ticks = Arc<[std::ops::Range<usize>]>;

/// A loaded capture.
#[derive(Clone)]
pub struct Corpus {
    pub spec: CorpusSpec,
    pub tracks: Vec<Track>,
    /// Each track's ticks in a batch run; empty otherwise.
    pub ticks: Vec<Ticks>,
}

impl std::fmt::Debug for Corpus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Corpus")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl Corpus {
    /// The track of runner player `player`.
    pub fn track_of(&self, player: u32) -> Option<Track> {
        let index = usize::try_from(player).ok()? % self.tracks.len().max(1);
        self.tracks.get(index).cloned()
    }

    /// The ticks of runner player `player`'s track in a batch run.
    pub fn ticks_of(&self, player: u32) -> Option<Ticks> {
        let index = usize::try_from(player).ok()? % self.tracks.len().max(1);
        self.ticks.get(index).cloned()
    }
}

#[derive(serde::Deserialize)]
struct Line {
    t: f64,
    conn: u64,
    dir: String,
    op: String,
    #[serde(default)]
    hex: Option<String>,
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    let value = |digit: u8| {
        char::from(digit)
            .to_digit(16)
            .and_then(|v| u8::try_from(v).ok())
    };
    digits
        .chunks_exact(2)
        .map(|pair| Some(value(pair[0])? << 4 | value(pair[1])?))
        .collect()
}

fn micros_of(seconds: f64) -> Option<u64> {
    let duration = std::time::Duration::try_from_secs_f64(seconds).ok()?;
    u64::try_from(duration.as_micros()).ok()
}

/// Load the capture at `path`, without the messages whose tag is in
/// `exclude_tags`. With `tick_gap_us` (a per-tick batch run, #2050), group
/// each track into ticks: a capture gap above `tick_gap_us`, or a full
/// batch, starts the next tick.
pub fn load(
    path: &Path,
    exclude_tags: &[String],
    tick_gap_us: Option<u64>,
) -> Result<Corpus, String> {
    if let Some(tag) = exclude_tags
        .iter()
        .find(|tag| !crate::game_model::is_frame_tag(tag.as_bytes()))
    {
        return Err(format!(
            "excluded corpus tag {tag:?} is not four ASCII letters or digits"
        ));
    }
    // One read: the digest names the bytes that supply the frames.
    let bytes =
        std::fs::read(path).map_err(|error| format!("read corpus {}: {error}", path.display()))?;
    let sha256 = crate::diagnostics::sha256_bytes(&bytes);
    let text = String::from_utf8(bytes)
        .map_err(|error| format!("read corpus {}: {error}", path.display()))?;
    // Per connection: the first and last time, the frames in order, and
    // each frame's time.
    #[allow(clippy::type_complexity)]
    let mut connections: Vec<(u64, u64, u64, Vec<Box<[u8]>>, Vec<u64>)> = Vec::new();
    let (mut messages, mut untagged) = (0_u64, 0_u64);
    for (number, raw) in text.lines().enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        let line: Line = serde_json::from_str(raw)
            .map_err(|error| format!("corpus line {}: {error}", number + 1))?;
        if line.dir != "c2s" || line.op != "binary" {
            continue;
        }
        let frame = line
            .hex
            .as_deref()
            .and_then(decode_hex)
            .ok_or_else(|| format!("corpus line {}: no valid hex message", number + 1))?;
        messages += 1;
        let Some(tag) = frame
            .get(8..MIN_FRAME_BYTES)
            .filter(|tag| crate::game_model::is_frame_tag(tag))
        else {
            untagged += 1;
            continue;
        };
        if exclude_tags
            .iter()
            .any(|excluded| excluded.as_bytes() == tag)
        {
            continue;
        }
        let at_us = micros_of(line.t)
            .ok_or_else(|| format!("corpus line {}: time {} is invalid", number + 1, line.t))?;
        match connections.iter_mut().find(|entry| entry.0 == line.conn) {
            Some(entry) => {
                entry.2 = entry.2.max(at_us);
                entry.3.push(frame.into_boxed_slice());
                entry.4.push(at_us);
            }
            None => connections.push((
                line.conn,
                at_us,
                at_us,
                vec![frame.into_boxed_slice()],
                vec![at_us],
            )),
        }
    }
    if untagged.saturating_mul(100) > messages.saturating_mul(MAX_UNTAGGED_PERCENT) {
        return Err(format!(
            "corpus {}: {untagged} of {messages} client binary messages have no frame tag \
             (four ASCII letters or digits after an 8-byte prefix)",
            path.display()
        ));
    }
    if connections.is_empty() {
        return Err(format!(
            "corpus {} has no client binary message",
            path.display()
        ));
    }
    connections.sort_by_key(|entry| entry.1);
    let mut specs = Vec::with_capacity(connections.len());
    let mut tracks = Vec::with_capacity(connections.len());
    let mut all_ticks = Vec::new();
    for (conn, first_us, last_us, frames, times) in connections {
        let gaps = u64::try_from(frames.len() - 1).unwrap_or(u64::MAX);
        if gaps == 0 || last_us == first_us {
            return Err(format!(
                "corpus connection {conn} has no span: a track needs two messages at two times"
            ));
        }
        let bytes = frames
            .iter()
            .map(|frame| u64::try_from(frame.len()).unwrap_or(u64::MAX))
            .fold(0_u64, u64::saturating_add);
        let max_frame_bytes = frames
            .iter()
            .map(|frame| u64::try_from(frame.len()).unwrap_or(u64::MAX))
            .max()
            .unwrap_or(0);
        let ticks = match tick_gap_us {
            Some(gap_us) => {
                let (spec, ticks) = group_ticks(conn, &frames, &times, gap_us)?;
                all_ticks.push(ticks);
                Some(spec)
            }
            None => None,
        };
        specs.push(TrackSpec {
            frames: gaps + 1,
            bytes,
            max_frame_bytes,
            period_us: ((last_us - first_us) / gaps).max(1),
            ticks,
        });
        tracks.push(Track::from(frames));
    }
    Ok(Corpus {
        spec: CorpusSpec {
            path: path.to_path_buf(),
            sha256,
            exclude_tags: exclude_tags.to_vec(),
            untagged_messages: untagged,
            tick_gap_us,
            tracks: specs,
        },
        tracks,
        ticks: all_ticks,
    })
}

/// Group one connection's frames into ticks (#2050): the next frame joins
/// the current tick when its capture gap is at most `gap_us` and the tick
/// has room for it: at most [`MAX_TICK_MESSAGES`] messages and
/// [`MAX_TICK_BYTES`] of batch body. A frame that alone does not fit is
/// refused, as is a time that goes back: the capture order would not be the
/// send order.
fn group_ticks(
    conn: u64,
    frames: &[Box<[u8]>],
    times: &[u64],
    gap_us: u64,
) -> Result<(TickSpec, Ticks), String> {
    let mut ticks: Vec<std::ops::Range<usize>> = Vec::new();
    let mut previous_us: Option<u64> = None;
    let mut tick_bytes = 0_usize;
    // Ticks that start after a capture gap, not after a batch limit.
    let mut capture_ticks = 0_u64;
    for (index, at_us) in times.iter().copied().enumerate() {
        let message_bytes = crate::game_model::batch_message_bytes(
            frames.get(index).map_or(0, |frame| frame.len()),
        );
        if message_bytes > MAX_TICK_BYTES {
            return Err(format!(
                "corpus connection {conn}: message {index} needs {message_bytes} bytes in a \
                 batch, above the {MAX_TICK_BYTES}-byte tick limit"
            ));
        }
        let (joins, after_gap) = match (previous_us, ticks.last()) {
            (Some(previous), Some(tick)) => {
                if at_us < previous {
                    return Err(format!(
                        "corpus connection {conn}: message {index} goes back in time \
                         ({at_us} us after {previous} us)"
                    ));
                }
                let within = at_us - previous <= gap_us;
                let fits =
                    tick.len() < MAX_TICK_MESSAGES && tick_bytes + message_bytes <= MAX_TICK_BYTES;
                (within && fits, !within)
            }
            _ => (false, true),
        };
        if after_gap {
            capture_ticks += 1;
        }
        match ticks.last_mut() {
            Some(tick) if joins => {
                tick.end = index + 1;
                tick_bytes += message_bytes;
            }
            _ => {
                ticks.push(index..index + 1);
                tick_bytes = message_bytes;
            }
        }
        previous_us = Some(at_us);
    }
    // A track whose capture is one burst has no tick structure: only the
    // batch limits would split it.
    if capture_ticks < 2 {
        return Err(format!(
            "corpus connection {conn} has one tick: a batch track needs two ticks more \
             than {gap_us} us apart"
        ));
    }
    let sizes = ticks
        .iter()
        .map(|tick| u16::try_from(tick.len()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| format!("corpus connection {conn}: a tick exceeds the size field"))?;
    let body_bytes = |tick: &std::ops::Range<usize>| {
        frames
            .get(tick.clone())
            .unwrap_or_default()
            .iter()
            .map(|frame| u64::try_from(crate::game_model::batch_message_bytes(frame.len())))
            .try_fold(0_u64, |total, bytes| total.checked_add(bytes.ok()?))
            .unwrap_or(u64::MAX)
    };
    let spec = TickSpec {
        ticks: u64::try_from(ticks.len()).unwrap_or(u64::MAX),
        max_tick_messages: ticks
            .iter()
            .map(|tick| u64::try_from(tick.len()).unwrap_or(u64::MAX))
            .max()
            .unwrap_or(0),
        max_tick_bytes: ticks.iter().map(body_bytes).max().unwrap_or(0),
        sizes,
    };
    Ok((spec, Ticks::from(ticks)))
}

/// Load the capture that `spec` names, and refuse a file that changed since
/// the config recorded it.
pub fn load_spec(spec: &CorpusSpec) -> Result<Corpus, String> {
    let corpus = load(&spec.path, &spec.exclude_tags, spec.tick_gap_us)?;
    if corpus.spec != *spec {
        return Err(format!(
            "corpus {} changed since the run config recorded it (sha256 {} now, {} recorded)",
            spec.path.display(),
            corpus.spec.sha256,
            spec.sha256
        ));
    }
    Ok(corpus)
}

/// A synthetic capture for tests: `connections` connections that each send
/// `frames` frames, one every `period_us`, with tags and sizes that vary.
#[cfg(test)]
pub(crate) fn synthetic_capture(connections: u64, frames: u64, period_us: u64) -> String {
    synthetic_tick_capture(connections, frames, 1, period_us)
}

/// A synthetic capture of ticks (#2050): `connections` connections that
/// each send `ticks` ticks of `per_tick` frames, one tick every
/// `period_us`, with the frames of a tick 500 us apart.
#[cfg(test)]
pub(crate) fn synthetic_tick_capture(
    connections: u64,
    ticks: u64,
    per_tick: u64,
    period_us: u64,
) -> String {
    let mut lines = vec![
        r#"{"t":0.5,"conn":9,"dir":"c2s","op":"text","len":2,"ws_header":6,"text":"{}"}"#
            .to_string(),
    ];
    for index in 0..ticks * per_tick {
        let (tick, within) = (index / per_tick, index % per_tick);
        for conn in 0..connections {
            let mut frame = vec![1, 0, 0, 0, 0, 0, 0, 0];
            frame.extend_from_slice(if index % 3 == 0 { b"EHS4" } else { b"MVS5" });
            let body = 4 + (index * 7 + conn * 13) % 90;
            frame.extend((0..body).map(|byte| b'a' + u8::try_from(byte % 7).unwrap_or(0)));
            let hex: String = frame.iter().map(|byte| format!("{byte:02x}")).collect();
            let at_us = 1_000_000 + conn * 1_000 + tick * period_us + within * 500;
            let seconds = format!("{}.{:06}", at_us / 1_000_000, at_us % 1_000_000);
            for dir in ["c2s", "s2c"] {
                lines.push(format!(
                    r#"{{"t":{seconds},"conn":{},"dir":"{dir}","op":"binary","len":{},"ws_header":6,"hex":"{hex}"}}"#,
                    conn + 2,
                    frame.len()
                ));
            }
        }
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(text: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("corpus directory");
        let path = directory.path().join("capture.jsonl");
        std::fs::write(&path, text).expect("write capture");
        (directory, path)
    }

    #[test]
    fn a_capture_loads_one_track_per_connection() {
        let (_directory, path) = write(&synthetic_capture(2, 50, 100_000));
        let corpus = load(&path, &[], None).expect("load");
        assert_eq!(corpus.tracks.len(), 2);
        assert_eq!(corpus.spec.tracks.len(), 2);
        for (spec, track) in corpus.spec.tracks.iter().zip(&corpus.tracks) {
            assert_eq!(spec.frames, 50);
            assert_eq!(spec.period_us, 100_000);
            assert_eq!(
                spec.bytes,
                track
                    .iter()
                    .map(|frame| u64::try_from(frame.len()).expect("len"))
                    .sum::<u64>()
            );
            assert!(track.iter().all(|frame| frame.len() >= MIN_FRAME_BYTES));
        }
        assert_eq!(&corpus.tracks[0][0][8..12], b"EHS4");
        // Player p replays track p % tracks.
        assert!(Arc::ptr_eq(
            &corpus.track_of(2).expect("track"),
            &corpus.tracks[0]
        ));
        assert_eq!(corpus.spec.track_of(3), corpus.spec.tracks.get(1));
        assert_eq!(
            load_spec(&corpus.spec).expect("same file").spec,
            corpus.spec
        );
        // An excluded tag drops its messages: every third frame is EHS4.
        let without = load(&path, &["EHS4".to_string()], None).expect("load without EHS4");
        assert_eq!(without.spec.tracks[0].frames, 33);
        assert!(without.tracks[0]
            .iter()
            .all(|frame| &frame[8..12] == b"MVS5"));
        assert!(load(&path, &["EH".to_string()], None).is_err());
        // A changed file is refused.
        std::fs::write(&path, synthetic_capture(2, 51, 100_000)).expect("rewrite");
        let error = load_spec(&corpus.spec).expect_err("changed capture");
        assert!(error.contains("changed since"), "{error}");
    }

    /// A capture of connection 2 with one tagged frame at each time (in
    /// microseconds after 1 s); frame `i` has `i % 300` body bytes.
    fn capture_at(times: &[u64]) -> String {
        capture_with(times, |index| index % 300)
    }

    /// [`capture_at`] with `body` bytes after each frame's head.
    fn capture_at_sized(times: &[u64], body: usize) -> String {
        capture_with(times, |_| body)
    }

    fn capture_with(times: &[u64], body: impl Fn(usize) -> usize) -> String {
        times
            .iter()
            .enumerate()
            .map(|(index, at)| {
                let mut frame = vec![1, 0, 0, 0, 0, 0, 0, 0];
                frame.extend_from_slice(b"MVS5");
                frame.extend(std::iter::repeat_n(b'a', body(index)));
                let hex: String = frame.iter().map(|byte| format!("{byte:02x}")).collect();
                let at_us = 1_000_000 + at;
                format!(
                    r#"{{"t":{}.{:06},"conn":2,"dir":"c2s","op":"binary","hex":"{hex}"}}"#,
                    at_us / 1_000_000,
                    at_us % 1_000_000
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// #2050: with a tick gap, each track is grouped into ticks. A message
    /// joins the tick when its capture gap is at most the gap; a larger gap
    /// or a full batch starts the next tick. The spec records each tick's
    /// size, and the track keeps its message period. A time that goes back,
    /// or a track of one tick, is refused only in a batch run.
    #[test]
    fn a_tick_gap_groups_each_track_into_ticks() {
        let (_directory, path) = write(&capture_at(&[0, 1_000, 2_500, 10_000, 12_001, 20_000]));
        let corpus = load(&path, &[], Some(TICK_GAP_US)).expect("load with ticks");
        assert_eq!(corpus.spec.tick_gap_us, Some(TICK_GAP_US));
        assert_eq!(&*corpus.ticks[0], &[0..3, 3..4, 4..5, 5..6]);
        let ticks = corpus.spec.tracks[0].ticks.clone().expect("tick spec");
        let tick_bytes: usize = corpus.tracks[0][0..3]
            .iter()
            .map(|frame| crate::game_model::batch_message_bytes(frame.len()))
            .sum();
        assert_eq!(
            ticks,
            TickSpec {
                ticks: 4,
                max_tick_messages: 3,
                max_tick_bytes: u64::try_from(tick_bytes).expect("bytes"),
                sizes: vec![3, 1, 1, 1],
            }
        );
        // A tick's send goes at its first message's slot: the sends below a
        // slot are the ticks that start below it, cycle after cycle.
        assert_eq!(ticks.starts(), [0, 3, 4, 5]);
        for (slots, sends) in [
            (0, 0),
            (1, 1),
            (3, 1),
            (4, 2),
            (6, 4),
            (7, 5),
            (10, 6),
            (12, 8),
        ] {
            assert_eq!(ticks.sends_below(6, slots), sends, "{slots} slots");
        }
        assert_eq!(corpus.spec.tracks[0].period_us, 20_000 / 5);
        assert_eq!(corpus.spec.tracks[0].max_send_bytes(), ticks.max_tick_bytes);
        assert!(Arc::ptr_eq(
            &corpus.ticks_of(1).expect("ticks"),
            &corpus.ticks[0]
        ));
        corpus.spec.validate().expect("valid batch spec");
        assert_eq!(
            load_spec(&corpus.spec).expect("same file").spec,
            corpus.spec
        );
        // The same file without a gap has no ticks.
        let plain = load(&path, &[], None).expect("load without ticks");
        assert!(plain.ticks.is_empty() && plain.spec.tracks[0].ticks.is_none());
        // A spec whose tracks and gap disagree is refused.
        let mut mixed = corpus.spec.clone();
        mixed.tick_gap_us = None;
        assert!(mixed.validate().is_err());
        // So is a recorded spec whose tick sizes do not describe the track.
        for sizes in [
            vec![2, 1, 1, 1],
            vec![3, 1, 1],
            vec![2, 2, 1, 1],
            vec![3, 0, 1, 1, 1],
            vec![],
        ] {
            let mut wrong = corpus.spec.clone();
            if let Some(ticks) = wrong.tracks[0].ticks.as_mut() {
                ticks.ticks = u64::try_from(sizes.len()).expect("ticks");
                ticks.sizes = sizes.clone();
            }
            assert!(wrong.validate().is_err(), "{sizes:?}");
        }
        corpus.spec.validate().expect("the loaded spec is valid");
        // A full batch starts the next tick.
        let mut times = vec![0; MAX_TICK_MESSAGES + 1];
        times.push(1_000_000);
        // Frames of 12 bytes (15 in a batch) fill 4,096 messages first.
        let (_full, path) = write(&capture_at_sized(&times, 0));
        let full = load(&path, &[], Some(TICK_GAP_US)).expect("load a full tick");
        assert_eq!(
            &*full.ticks[0],
            &[
                0..MAX_TICK_MESSAGES,
                MAX_TICK_MESSAGES..MAX_TICK_MESSAGES + 1,
                MAX_TICK_MESSAGES + 1..MAX_TICK_MESSAGES + 2
            ]
        );
        // A tick closes before its body would pass the byte limit: frames
        // of 312 bytes (317 in a batch) at one time fill ticks of 205.
        let per_tick = MAX_TICK_BYTES / crate::game_model::batch_message_bytes(312);
        let mut times = vec![0; 400];
        times.push(1_000_000);
        let (_bytes, path) = write(&capture_at_sized(&times, 300));
        let sized = load(&path, &[], Some(TICK_GAP_US)).expect("load byte-limited ticks");
        assert_eq!(per_tick, 205);
        assert_eq!(&*sized.ticks[0], &[0..per_tick, per_tick..400, 400..401]);
        let largest = sized.spec.tracks[0]
            .ticks
            .as_ref()
            .expect("ticks")
            .max_tick_bytes;
        assert!(
            largest <= u64::try_from(MAX_TICK_BYTES).expect("limit"),
            "{largest}"
        );
        // A frame that alone does not fit a tick is refused.
        let (_huge, path) = write(&capture_at_sized(&[0, 10_000], MAX_TICK_BYTES));
        let error = load(&path, &[], Some(TICK_GAP_US)).expect_err("oversized frame");
        assert!(error.contains("tick limit"), "{error}");
        // One burst that the batch limits split is still one tick.
        let mut burst = vec![0; MAX_TICK_MESSAGES];
        burst.push(1);
        let (_burst, path) = write(&capture_at_sized(&burst, 0));
        let error = load(&path, &[], Some(TICK_GAP_US)).expect_err("one burst");
        assert!(error.contains("has one tick"), "{error}");
        // A time that goes back, or a single tick, is refused with a gap.
        for (times, wanted) in [
            (&[0, 5_000, 4_000, 9_000][..], "goes back in time"),
            (&[0, 1_000, 2_000][..], "has one tick"),
        ] {
            let (_bad, path) = write(&capture_at(times));
            let error = load(&path, &[], Some(TICK_GAP_US)).expect_err(wanted);
            assert!(error.contains(wanted), "{error}");
            load(&path, &[], None).expect("no gap, no refusal");
        }
    }

    #[test]
    fn a_few_untagged_messages_are_skipped_and_counted() {
        let mut text = synthetic_capture(2, 100, 10_000);
        // One message of 201 puts its tag first and has no prefix.
        text.push_str(
            r#"{"t":9.0,"conn":2,"dir":"c2s","op":"binary","hex":"4c444f3105626c616465056165676973"}"#,
        );
        let (_directory, path) = write(&text);
        let corpus = load(&path, &[], None).expect("load");
        assert_eq!(corpus.spec.untagged_messages, 1);
        assert_eq!(corpus.spec.tracks[0].frames, 100);
        // Three of 203 is more than 1%.
        for _ in 0..2 {
            text.push_str(
                "\n{\"t\":9.5,\"conn\":3,\"dir\":\"c2s\",\"op\":\"binary\",\"hex\":\"00\"}",
            );
        }
        let (_directory, path) = write(&text);
        let error = load(&path, &[], None).expect_err("too many untagged");
        assert!(error.contains("3 of 203 client binary messages"), "{error}");
    }

    #[test]
    fn bad_captures_are_refused() {
        let line = |conn: u64, t: &str, hex: &str| {
            format!(r#"{{"t":{t},"conn":{conn},"dir":"c2s","op":"binary","hex":"{hex}"}}"#)
        };
        let head = "0100000000000000454853340a";
        for (text, wanted) in [
            (String::new(), "no client binary message"),
            (line(1, "1.0", "0100"), "have no frame tag"),
            (line(1, "1.0", "zz"), "no valid hex message"),
            (
                line(1, "1.0", "010000000000000045482d340a"),
                "1 of 1 client binary messages have no frame tag",
            ),
            (line(1, "1.0", head), "has no span"),
            (
                format!("{}\n{}", line(1, "1.0", head), line(1, "1.0", head)),
                "has no span",
            ),
            (line(1, "-1.0", head), "is invalid"),
            ("{".to_string(), "corpus line 1"),
        ] {
            let (_directory, path) = write(&text);
            let error = load(&path, &[], None).expect_err(wanted);
            assert!(error.contains(wanted), "{wanted}: {error}");
        }
    }
}
