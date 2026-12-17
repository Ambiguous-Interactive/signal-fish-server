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

/// The facts of one track that the run config records.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackSpec {
    pub frames: u64,
    pub bytes: u64,
    pub max_frame_bytes: u64,
    /// The mean period of the track: its span over its frame gaps.
    pub period_us: u64,
}

/// The capture that a run replays, as its config records it. Replay rebuilds
/// the schedule from the tracks' periods without the file.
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
        Ok(())
    }

    /// The track of runner player `player`.
    pub fn track_of(&self, player: u32) -> Option<&TrackSpec> {
        let index = usize::try_from(player).ok()? % self.tracks.len().max(1);
        self.tracks.get(index)
    }

    /// The payload memory of one room of `players` for the run's admission
    /// check: each sender holds one frame of its track. The tracks
    /// themselves are loaded once per run.
    pub fn room_payload_bytes(&self, players: u32) -> Option<u64> {
        (0..players).try_fold(0_u64, |total, player| {
            total.checked_add(self.track_of(player)?.max_frame_bytes)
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

/// A loaded capture.
#[derive(Clone)]
pub struct Corpus {
    pub spec: CorpusSpec,
    pub tracks: Vec<Track>,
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
/// `exclude_tags`.
pub fn load(path: &Path, exclude_tags: &[String]) -> Result<Corpus, String> {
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
    // Per connection: the first and last time and the frames, in order.
    let mut connections: Vec<(u64, u64, u64, Vec<Box<[u8]>>)> = Vec::new();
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
            }
            None => connections.push((line.conn, at_us, at_us, vec![frame.into_boxed_slice()])),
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
    for (conn, first_us, last_us, frames) in connections {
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
        specs.push(TrackSpec {
            frames: gaps + 1,
            bytes,
            max_frame_bytes,
            period_us: ((last_us - first_us) / gaps).max(1),
        });
        tracks.push(Track::from(frames));
    }
    Ok(Corpus {
        spec: CorpusSpec {
            path: path.to_path_buf(),
            sha256,
            exclude_tags: exclude_tags.to_vec(),
            untagged_messages: untagged,
            tracks: specs,
        },
        tracks,
    })
}

/// Load the capture that `spec` names, and refuse a file that changed since
/// the config recorded it.
pub fn load_spec(spec: &CorpusSpec) -> Result<Corpus, String> {
    let corpus = load(&spec.path, &spec.exclude_tags)?;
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
    let mut lines = vec![
        r#"{"t":0.5,"conn":9,"dir":"c2s","op":"text","len":2,"ws_header":6,"text":"{}"}"#
            .to_string(),
    ];
    for index in 0..frames {
        for conn in 0..connections {
            let mut frame = vec![1, 0, 0, 0, 0, 0, 0, 0];
            frame.extend_from_slice(if index % 3 == 0 { b"EHS4" } else { b"MVS5" });
            let body = 4 + (index * 7 + conn * 13) % 90;
            frame.extend((0..body).map(|byte| b'a' + u8::try_from(byte % 7).unwrap_or(0)));
            let hex: String = frame.iter().map(|byte| format!("{byte:02x}")).collect();
            let at_us = 1_000_000 + conn * 1_000 + index * period_us;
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
        let corpus = load(&path, &[]).expect("load");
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
        let without = load(&path, &["EHS4".to_string()]).expect("load without EHS4");
        assert_eq!(without.spec.tracks[0].frames, 33);
        assert!(without.tracks[0]
            .iter()
            .all(|frame| &frame[8..12] == b"MVS5"));
        assert!(load(&path, &["EH".to_string()]).is_err());
        // A changed file is refused.
        std::fs::write(&path, synthetic_capture(2, 51, 100_000)).expect("rewrite");
        let error = load_spec(&corpus.spec).expect_err("changed capture");
        assert!(error.contains("changed since"), "{error}");
    }

    #[test]
    fn a_few_untagged_messages_are_skipped_and_counted() {
        let mut text = synthetic_capture(2, 100, 10_000);
        // One message of 201 puts its tag first and has no prefix.
        text.push_str(
            r#"{"t":9.0,"conn":2,"dir":"c2s","op":"binary","hex":"4c444f3105626c616465056165676973"}"#,
        );
        let (_directory, path) = write(&text);
        let corpus = load(&path, &[]).expect("load");
        assert_eq!(corpus.spec.untagged_messages, 1);
        assert_eq!(corpus.spec.tracks[0].frames, 100);
        // Three of 203 is more than 1%.
        for _ in 0..2 {
            text.push_str(
                "\n{\"t\":9.5,\"conn\":3,\"dir\":\"c2s\",\"op\":\"binary\",\"hex\":\"00\"}",
            );
        }
        let (_directory, path) = write(&text);
        let error = load(&path, &[]).expect_err("too many untagged");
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
            let error = load(&path, &[]).expect_err(wanted);
            assert!(error.contains(wanted), "{wanted}: {error}");
        }
    }
}
