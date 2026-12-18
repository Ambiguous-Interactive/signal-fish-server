//! Game-data codec bodies for the capacity runner (#2058), as
//! `docs/protocol.md` ("Game-data codecs") defines them. The server never
//! decodes a codec body; the SDKs and this runner do.
//!
//! - `zstd`: a LEB128 varint (u32) decoded length, then one complete zstd
//!   frame that decodes to exactly that length.
//! - `zstd_stream`: the encoder output for one frame, flushed so that the
//!   recipient can decode it at once. The bodies from a reset frame up to
//!   the next reset form one zstd frame. The window is at most 1 MiB.
//!
//! Both use level 3, no checksum and no content size (the `zstd` varint
//! gives the length). The stream window is 128 KiB, the SDK default.

use zstd::stream::raw::{CParameter, DParameter, Decoder, Encoder, InBuffer, Operation, OutBuffer};

/// The compression level of both codecs.
pub(crate) const CODEC_LEVEL: i32 = 3;
/// The `zstd_stream` encoder window: 128 KiB.
pub(crate) const STREAM_WINDOW_LOG: u32 = 17;
/// The largest window that a decoder accepts: 1 MiB.
const MAX_WINDOW_LOG: u32 = 20;
/// The memory of one `zstd_stream` decoder with the 128 KiB window, rounded
/// up: 311 KB measured on the zstd 1.6.0 that `zstd-sys` builds. A runner
/// recipient holds one per sender, so a run's admission charges it.
pub(crate) const STREAM_DECODER_BYTES: u64 = 320 * 1024;
/// The memory of one `zstd_stream` encoder at level 3 with the 128 KiB
/// window, rounded up: 990 KB measured. A runner sender holds one.
pub(crate) const STREAM_ENCODER_BYTES: u64 = 1024 * 1024;
/// The scratch size of one encoder or decoder step.
const SCRATCH: usize = 16 * 1024;
/// The bytes that prime one `zstd_stream` context: three windows, more than
/// its window and block buffers hold, so every page of them is written once.
const PRIME_BYTES: usize = 3 << STREAM_WINDOW_LOG;

/// Incompressible bytes that prime a `zstd_stream` context: raw blocks pass
/// through every buffer of the encoder and the decoder.
fn prime_payload() -> &'static [u8] {
    static PAYLOAD: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    PAYLOAD.get_or_init(|| {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        (0..PRIME_BYTES)
            .map(|_| {
                // xorshift64: fixed bytes that zstd cannot compress.
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect()
    })
}

/// One `zstd_stream` reset body of [`prime_payload`], made once.
fn prime_frame() -> Result<&'static [u8], String> {
    static FRAME: std::sync::OnceLock<Result<Vec<u8>, String>> = std::sync::OnceLock::new();
    FRAME
        .get_or_init(|| StreamEncoder::new()?.encode(prime_payload(), true))
        .as_deref()
        .map_err(Clone::clone)
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value.to_le_bytes()[0] | 0x80);
        value >>= 7;
    }
    out.push(value.to_le_bytes()[0]);
}

/// The value and the byte length of a leading `u32` varint, by the rule of
/// the server's compact codec: at most five bytes, a fifth byte of at most
/// `0x0f`, and no trailing zero group.
fn read_varint(bytes: &[u8]) -> Result<(u32, usize), String> {
    let mut value = 0u32;
    for (index, &byte) in bytes.iter().take(5).enumerate() {
        if index == 4 && byte > 0x0f {
            return Err("zstd body: length varint above u32".to_string());
        }
        value |= u32::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            if byte == 0 && index > 0 {
                return Err("zstd body: length varint is not minimal".to_string());
            }
            return Ok((value, index + 1));
        }
    }
    Err("zstd body: truncated length varint".to_string())
}

/// A reusable `zstd` body encoder: one compression context for every body
/// of a sender, as a client keeps one.
pub(crate) struct ZstdEncoder {
    compressor: zstd::bulk::Compressor<'static>,
}

impl ZstdEncoder {
    pub(crate) fn new() -> Result<Self, String> {
        let mut compressor =
            zstd::bulk::Compressor::new(CODEC_LEVEL).map_err(|error| format!("zstd: {error}"))?;
        compressor
            .context_mut()
            .set_parameter(CParameter::ContentSizeFlag(false))
            .map_err(|code| format!("zstd parameter: {code}"))?;
        Ok(Self { compressor })
    }

    /// Encode one `zstd` body: the length varint and one zstd frame.
    pub(crate) fn encode(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        let frame = self
            .compressor
            .compress(payload)
            .map_err(|error| format!("zstd: {error}"))?;
        let mut body = Vec::with_capacity(5 + frame.len());
        write_varint(&mut body, u64::try_from(payload.len()).unwrap_or(u64::MAX));
        body.extend_from_slice(&frame);
        Ok(body)
    }
}

impl std::fmt::Debug for ZstdEncoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ZstdEncoder")
            .finish_non_exhaustive()
    }
}

/// Encode one `zstd` body with a new context.
pub(crate) fn encode_zstd(payload: &[u8]) -> Result<Vec<u8>, String> {
    ZstdEncoder::new()?.encode(payload)
}

/// Decode a `zstd` body. A body that claims or decodes to more than
/// `max_len` bytes, or to a length other than its prefix, is refused.
pub(crate) fn decode_zstd(body: &[u8], max_len: usize) -> Result<Vec<u8>, String> {
    let (claimed, prefix) = read_varint(body)?;
    let claimed = usize::try_from(claimed).map_err(|_| "zstd body: length overflow".to_string())?;
    if claimed > max_len {
        return Err(format!(
            "zstd body: length {claimed} above the cap {max_len}"
        ));
    }
    let frame = body.get(prefix..).unwrap_or_default();
    // The body holds one complete frame: a second frame after it is refused,
    // although the bulk decoder would append its bytes.
    let first = zstd::zstd_safe::find_frame_compressed_size(frame)
        .map_err(|code| format!("zstd body: no complete frame ({code})"))?;
    if first != frame.len() {
        return Err(format!(
            "zstd body: {} bytes follow its frame",
            frame.len() - first
        ));
    }
    // One decompressor per thread: a new one per body would allocate its
    // context for each frame.
    thread_local! {
        static DECOMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
            const { std::cell::RefCell::new(None) };
    }
    let decoded = DECOMPRESSOR
        .with(|cell| {
            let mut slot = cell.borrow_mut();
            let decompressor = match slot.as_mut() {
                Some(decompressor) => decompressor,
                None => slot.insert(zstd::bulk::Decompressor::new()?),
            };
            decompressor.decompress(frame, claimed)
        })
        .map_err(|error| format!("zstd body: {error}"))?;
    if decoded.len() != claimed {
        return Err(format!(
            "zstd body: decoded {} bytes, the prefix says {claimed}",
            decoded.len()
        ));
    }
    Ok(decoded)
}

/// A sender's `zstd_stream` encoder.
pub(crate) struct StreamEncoder {
    inner: Encoder<'static>,
    scratch: Vec<u8>,
}

impl StreamEncoder {
    pub(crate) fn new() -> Result<Self, String> {
        let mut inner =
            Encoder::new(CODEC_LEVEL).map_err(|error| format!("zstd_stream: {error}"))?;
        inner
            .set_parameter(CParameter::WindowLog(STREAM_WINDOW_LOG))
            .and_then(|()| inner.set_parameter(CParameter::ContentSizeFlag(false)))
            .map_err(|error| format!("zstd_stream parameter: {error}"))?;
        Ok(Self {
            inner,
            scratch: vec![0; SCRATCH],
        })
    }

    /// An encoder whose context is allocated and written through before the
    /// run (#2051 window 16). zstd allocates a context's memory at its first
    /// frame, and the first pass through its buffers faults in each page:
    /// about 1 MB for each sender at once when the sends start, which held
    /// the generator's workers for up to 250 ms. The stream it leaves is
    /// never sent: a session's first frame resets.
    pub(crate) fn primed() -> Result<Self, String> {
        let mut encoder = Self::new()?;
        let error = |error: std::io::Error| format!("zstd_stream prime: {error}");
        let payload = prime_payload();
        let mut input = InBuffer::around(payload);
        while input.pos() < payload.len() {
            let mut output = OutBuffer::around(encoder.scratch.as_mut_slice());
            encoder.inner.run(&mut input, &mut output).map_err(error)?;
        }
        loop {
            let mut output = OutBuffer::around(encoder.scratch.as_mut_slice());
            if encoder.inner.flush(&mut output).map_err(error)? == 0 {
                return Ok(encoder);
            }
        }
    }

    /// The body of the next frame. A reset starts a new zstd frame, so a
    /// recipient can decode from it without the earlier bodies.
    pub(crate) fn encode(&mut self, payload: &[u8], reset: bool) -> Result<Vec<u8>, String> {
        let error = |error: std::io::Error| format!("zstd_stream: {error}");
        if reset {
            self.inner.reinit().map_err(error)?;
        }
        let mut body = Vec::new();
        let mut input = InBuffer::around(payload);
        while input.pos() < payload.len() {
            let mut output = OutBuffer::around(self.scratch.as_mut_slice());
            self.inner.run(&mut input, &mut output).map_err(error)?;
            let written = output.pos();
            body.extend_from_slice(self.scratch.get(..written).unwrap_or_default());
        }
        loop {
            let mut output = OutBuffer::around(self.scratch.as_mut_slice());
            let remaining = self.inner.flush(&mut output).map_err(error)?;
            let written = output.pos();
            body.extend_from_slice(self.scratch.get(..written).unwrap_or_default());
            if remaining == 0 {
                return Ok(body);
            }
        }
    }
}

/// A recipient's `zstd_stream` decoder for one sender incarnation.
impl std::fmt::Debug for StreamDecoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StreamDecoder")
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

pub(crate) struct StreamDecoder {
    inner: Decoder<'static>,
    scratch: Vec<u8>,
    /// Whether the decoder holds a stream: it got a reset frame, and no
    /// body failed since.
    active: bool,
}

impl StreamDecoder {
    pub(crate) fn new() -> Result<Self, String> {
        let mut inner = Decoder::new().map_err(|error| format!("zstd_stream: {error}"))?;
        inner
            .set_parameter(DParameter::WindowLogMax(MAX_WINDOW_LOG))
            .map_err(|error| format!("zstd_stream parameter: {error}"))?;
        Ok(Self {
            inner,
            scratch: vec![0; SCRATCH],
            active: false,
        })
    }

    /// A decoder whose buffers are allocated and written through before the
    /// run, as [`StreamEncoder::primed`] does for an encoder: it decodes one
    /// stream of [`prime_payload`] and drops it. It holds no stream after,
    /// so the sender's first frame must still be a reset.
    pub(crate) fn primed() -> Result<Self, String> {
        let mut decoder = Self::new()?;
        let frame = prime_frame()?;
        let mut input = InBuffer::around(frame);
        let mut decoded = 0usize;
        loop {
            let mut output = OutBuffer::around(decoder.scratch.as_mut_slice());
            decoder
                .inner
                .run(&mut input, &mut output)
                .map_err(|error| format!("zstd_stream prime: {error}"))?;
            let written = output.pos();
            decoded += written;
            if input.pos() == frame.len() && written < decoder.scratch.len() {
                break;
            }
        }
        if decoded != PRIME_BYTES {
            return Err(format!(
                "zstd_stream prime: decoded {decoded} bytes, not {PRIME_BYTES}"
            ));
        }
        Ok(decoder)
    }

    /// Decode the body of the next frame. A frame that is not a reset needs
    /// a stream. A failed body ends the stream, as the SDK rules say: the
    /// next frame must be a reset.
    pub(crate) fn decode(
        &mut self,
        body: &[u8],
        reset: bool,
        max_len: usize,
    ) -> Result<Vec<u8>, String> {
        if reset {
            self.inner
                .reinit()
                .map_err(|error| format!("zstd_stream: {error}"))?;
            self.active = true;
        } else if !self.active {
            return Err("zstd_stream: a frame before the stream's reset".to_string());
        }
        let decoded = self.run(body, max_len);
        if decoded.is_err() {
            self.active = false;
        }
        decoded
    }

    fn run(&mut self, body: &[u8], max_len: usize) -> Result<Vec<u8>, String> {
        let mut decoded = Vec::new();
        let mut input = InBuffer::around(body);
        loop {
            let mut output = OutBuffer::around(self.scratch.as_mut_slice());
            self.inner
                .run(&mut input, &mut output)
                .map_err(|error| format!("zstd_stream: {error}"))?;
            let written = output.pos();
            decoded.extend_from_slice(self.scratch.get(..written).unwrap_or_default());
            if decoded.len() > max_len {
                return Err(format!("zstd_stream: decoded more than the cap {max_len}"));
            }
            if input.pos() == body.len() && written < self.scratch.len() {
                return Ok(decoded);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payloads() -> Vec<Vec<u8>> {
        (0..40u8)
            .map(|index| {
                let mut payload =
                    br#"{"tick":0,"ents":[{"id":1,"x":12.5},{"id":2,"x":-3.0}]}"#.to_vec();
                payload[8] = b'0' + index % 10;
                payload.extend(std::iter::repeat_n(index, usize::from(index) * 50));
                payload
            })
            .collect()
    }

    #[test]
    fn zstd_bodies_round_trip_and_name_their_length() {
        let mut reused = ZstdEncoder::new().expect("zstd encoder");
        for payload in payloads().iter().chain([&Vec::new()]) {
            let body = encode_zstd(payload).expect("encode");
            // A reused context writes the same body.
            assert_eq!(reused.encode(payload).expect("reused encode"), body);
            let (claimed, _) = read_varint(&body).expect("prefix");
            assert_eq!(claimed, u32::try_from(payload.len()).expect("fits"));
            assert_eq!(decode_zstd(&body, payload.len()).expect("decode"), *payload);
        }
    }

    #[test]
    fn zstd_bodies_refuse_a_wrong_length_or_a_large_one() {
        let payload = payloads().pop().expect("a payload");
        let body = encode_zstd(&payload).expect("encode");
        let error = decode_zstd(&body, payload.len() - 1).expect_err("above the cap");
        assert!(error.contains("above the cap"), "{error}");
        // A prefix that claims one byte less than the frame holds.
        let mut short = Vec::new();
        write_varint(&mut short, u64::try_from(payload.len() - 1).expect("fits"));
        short.extend_from_slice(&body[read_varint(&body).expect("prefix").1..]);
        assert!(decode_zstd(&short, payload.len()).is_err());
        // A truncated frame.
        assert!(decode_zstd(&body[..body.len() - 1], payload.len()).is_err());
        assert!(decode_zstd(&[0x80, 0x80, 0x80, 0x80, 0x80], 10).is_err());
    }

    #[test]
    fn the_length_varint_is_a_minimal_u32() {
        assert_eq!(
            read_varint(&[0xff, 0xff, 0xff, 0xff, 0x0f]),
            Ok((u32::MAX, 5))
        );
        // 2^32 needs a fifth byte above 0x0f.
        let error = read_varint(&[0x80, 0x80, 0x80, 0x80, 0x10]).expect_err("2^32");
        assert!(error.contains("above u32"), "{error}");
        let error = read_varint(&[0x81, 0x00]).expect_err("trailing zero group");
        assert!(error.contains("not minimal"), "{error}");
        assert_eq!(read_varint(&[0x00]), Ok((0, 1)));
    }

    #[test]
    fn a_zstd_body_holds_exactly_one_frame() {
        let first = zstd::bulk::compress(b"a", CODEC_LEVEL).expect("frame a");
        let second = zstd::bulk::compress(b"b", CODEC_LEVEL).expect("frame b");
        let mut body = Vec::new();
        write_varint(&mut body, 2);
        body.extend_from_slice(&first);
        body.extend_from_slice(&second);
        let error = decode_zstd(&body, 16).expect_err("two frames");
        assert!(error.contains("follow its frame"), "{error}");
        let mut one = Vec::new();
        write_varint(&mut one, 1);
        one.extend_from_slice(&first);
        assert_eq!(decode_zstd(&one, 16).expect("one frame"), b"a");
    }

    #[test]
    fn a_stream_decodes_from_each_reset() {
        let payloads = payloads();
        let mut encoder = StreamEncoder::new().expect("encoder");
        let resets = [0, 25];
        let bodies: Vec<Vec<u8>> = payloads
            .iter()
            .enumerate()
            .map(|(index, payload)| {
                encoder
                    .encode(payload, resets.contains(&index))
                    .expect("encode")
            })
            .collect();
        // Later frames of the same stream cost less than a reset frame.
        assert!(bodies[1].len() < encode_zstd(&payloads[1]).expect("encode").len());

        // A recipient from the start decodes every frame.
        let mut from_start = StreamDecoder::new().expect("decoder");
        for (index, (body, payload)) in bodies.iter().zip(&payloads).enumerate() {
            let decoded = from_start
                .decode(body, resets.contains(&index), 4096)
                .expect("decode");
            assert_eq!(decoded, *payload, "frame {index}");
        }
        // A recipient that joins after the first reset waits for the next.
        let mut late = StreamDecoder::new().expect("decoder");
        let error = late.decode(&bodies[3], false, 4096).expect_err("no stream");
        assert!(error.contains("before the stream's reset"), "{error}");
        for (index, (body, payload)) in bodies.iter().zip(&payloads).enumerate().skip(25) {
            let decoded = late
                .decode(body, resets.contains(&index), 4096)
                .expect("decode");
            assert_eq!(decoded, *payload, "frame {index}");
        }
    }

    #[test]
    fn primed_contexts_write_and_read_the_same_streams() {
        let payloads = payloads();
        let resets = [0, 25];
        let bodies = |mut encoder: StreamEncoder| -> Vec<Vec<u8>> {
            payloads
                .iter()
                .enumerate()
                .map(|(index, payload)| {
                    encoder
                        .encode(payload, resets.contains(&index))
                        .expect("encode")
                })
                .collect()
        };
        // Priming leaves no trace on the wire: the first frame resets.
        let fresh = bodies(StreamEncoder::new().expect("encoder"));
        assert_eq!(bodies(StreamEncoder::primed().expect("primed")), fresh);

        // A primed decoder holds no stream: it still waits for a reset.
        let mut decoder = StreamDecoder::primed().expect("primed decoder");
        let error = decoder
            .decode(&fresh[1], false, 4096)
            .expect_err("no stream");
        assert!(error.contains("before the stream's reset"), "{error}");
        for (index, (body, payload)) in fresh.iter().zip(&payloads).enumerate() {
            let decoded = decoder
                .decode(body, resets.contains(&index), 4096)
                .expect("decode");
            assert_eq!(decoded, *payload, "frame {index}");
        }
    }

    #[test]
    fn the_prime_frame_is_one_reset_of_three_windows() {
        let frame = prime_frame().expect("prime frame");
        // The prime bytes do not compress, so they pass through raw blocks.
        assert!(frame.len() > PRIME_BYTES, "{} bytes", frame.len());
        let mut decoder = StreamDecoder::new().expect("decoder");
        let decoded = decoder.decode(frame, true, PRIME_BYTES).expect("decode");
        assert_eq!(decoded, prime_payload());
    }

    #[test]
    fn a_failed_stream_body_ends_the_stream() {
        let payloads = payloads();
        let mut encoder = StreamEncoder::new().expect("encoder");
        let bodies: Vec<Vec<u8>> = payloads
            .iter()
            .enumerate()
            .map(|(index, payload)| encoder.encode(payload, index == 0).expect("encode"))
            .collect();
        let mut decoder = StreamDecoder::new().expect("decoder");
        assert_eq!(
            decoder.decode(&bodies[0], true, 4096).expect("reset"),
            payloads[0]
        );
        // A body above the cap fails and ends the stream.
        assert!(decoder.decode(&bodies[1], false, 8).is_err());
        let error = decoder
            .decode(&bodies[2], false, 4096)
            .expect_err("the stream ended");
        assert!(error.contains("before the stream's reset"), "{error}");
    }

    #[test]
    fn a_decoder_refuses_a_window_above_one_mebibyte() {
        let mut encoder = Encoder::new(CODEC_LEVEL).expect("encoder");
        encoder
            .set_parameter(CParameter::WindowLog(MAX_WINDOW_LOG + 1))
            .expect("window");
        let payload = vec![7u8; 4 << 20];
        let mut body = vec![0u8; 1 << 20];
        let mut input = InBuffer::around(payload.as_slice());
        let mut output = OutBuffer::around(body.as_mut_slice());
        while input.pos() < payload.len() {
            encoder.run(&mut input, &mut output).expect("run");
        }
        while encoder.flush(&mut output).expect("flush") > 0 {}
        let written = output.pos();
        let mut decoder = StreamDecoder::new().expect("decoder");
        assert!(decoder.decode(&body[..written], true, 8 << 20).is_err());
    }
}
