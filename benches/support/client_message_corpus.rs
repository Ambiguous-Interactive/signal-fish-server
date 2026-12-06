//! Frozen inbound client-message corpus for the parse benchmarks (#1924).
//!
//! Each line of `benches/fixtures/client_message_parse_corpus.tsv` is
//! `name<TAB>type<TAB>payload_len<TAB>frame`. `type` is the expected wire tag.
//! `payload_len` is the canonical JSON length of `GameData.data` or
//! `Signal.signal` (zero for other messages). The frame is the exact text the
//! server receives.
//!
//! The corpus holds:
//! - GameData payloads of exactly 64 B, 256 B, 1 KiB, and 4 KiB, in two
//!   shapes (float arrays, and one padding string), each with `type` first and
//!   with `data` first;
//! - a Signal whose `signal` value is 3,190 bytes (an SDP offer with `\r\n`
//!   escapes);
//! - every frame of `.llm/code-samples/protocol/v3-client-messages.jsonl`.
//!
//! The corpus is frozen. A changed byte changes the digest, and the benchmarks
//! refuse to measure. Change the digest only with a new baseline.

use sha2::{Digest, Sha256};
use signal_fish_server::websocket::allocation_benchmark::parse_client_text;

const CORPUS: &[u8] = include_bytes!("../fixtures/client_message_parse_corpus.tsv");
const CORPUS_SHA256: &str = "be38e7cf223e3c22c03267669d149e746d9de912e0ae1f32669631435d5e4392";

/// One corpus frame and the result the production parser must return.
pub struct Case {
    pub name: &'static str,
    pub type_name: &'static str,
    pub payload_len: usize,
    pub frame: &'static str,
}

/// Check the corpus digest, load every case, and check each case once through
/// the production parser. Panics if any check fails.
pub fn verified_cases() -> Vec<Case> {
    let digest: String = Sha256::digest(CORPUS)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(
        digest, CORPUS_SHA256,
        "client_message_parse_corpus.tsv changed; the parse baseline is frozen"
    );
    let text = std::str::from_utf8(CORPUS).expect("corpus is UTF-8");
    let mut cases = Vec::new();
    for line in text.lines() {
        let mut fields = line.splitn(4, '\t');
        let (Some(name), Some(type_name), Some(payload_len), Some(frame)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            panic!("corpus line needs four tab-separated fields: {line}");
        };
        let payload_len = payload_len.parse().expect("corpus payload length");
        assert!(
            cases.iter().all(|case: &Case| case.name != name),
            "duplicate corpus case {name}"
        );
        assert_eq!(
            parse_client_text(frame),
            Ok((type_name, payload_len)),
            "corpus case {name} no longer parses to its recorded result"
        );
        cases.push(Case {
            name,
            type_name,
            payload_len,
            frame,
        });
    }
    cases
}
