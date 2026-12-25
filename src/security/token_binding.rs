use std::fmt;
use std::sync::{Arc, Mutex};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;

pub const TOKEN_BINDING_VERSION: u8 = 2;
pub(crate) const TOKEN_BINDING_SUBPROTOCOL_V2: &str = "signalfish.tokenbinding.v2";
/// Largest exact integer shared by JSON/ECMAScript implementations.
pub const TOKEN_BINDING_MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
pub const TOKEN_BINDING_JSON_DOMAIN: &[u8] = b"signalfish.tokenbinding.v2\0json\0";
pub const TOKEN_BINDING_BINARY_DOMAIN: &[u8] = b"signalfish.tokenbinding.v2\0binary\0";
/// Domain of the trailing tag on a token-bound compact game-data frame
/// (#2049).
pub const TOKEN_BINDING_COMPACT_DOMAIN: &[u8] = b"signalfish.tokenbinding.v2\0compact\0";
/// Bytes of the truncated HMAC-SHA-256 tag that ends a compact frame.
pub const TOKEN_BINDING_COMPACT_TAG_LEN: usize = 16;
const TOKEN_BINDING_HKDF_INFO: &[u8] = b"signalfish.tokenbinding.v2/session-key";

/// RFC 6455 subprotocol names use the HTTP token grammar (RFC 9110 `tchar`).
/// Separators, whitespace, controls, and non-ASCII bytes cannot form a name.
#[must_use]
pub(crate) fn token_binding_subprotocol_is_valid_token(subprotocol: &str) -> bool {
    !subprotocol.is_empty()
        && subprotocol.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Whether a configured subprotocol name can carry the v2 wire contract.
///
/// Deployments may use an application-specific alias, but names in Signal
/// Fish's reserved namespace identify a concrete protocol version and must not
/// relabel the v2 challenge/proof exchange as v1 or a future version.
#[must_use]
pub(crate) fn token_binding_subprotocol_is_v2_compatible(subprotocol: &str) -> bool {
    let token = subprotocol.trim();
    !token
        .to_ascii_lowercase()
        .starts_with("signalfish.tokenbinding.")
        || token == TOKEN_BINDING_SUBPROTOCOL_V2
}

/// Supported token-binding signature schemes.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TokenBindingScheme {
    /// HKDF over a 16-byte handshake seed and a server-generated nonce.
    #[default]
    ServerNonceHkdfSha256,
    /// Protocol-v1 compatibility token. It remains deserializable so old
    /// configuration receives a precise validation error, but cannot be
    /// enabled because a client can replay all of its inputs on a new socket.
    SecWebsocketKeySha256,
}

impl TokenBindingScheme {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::ServerNonceHkdfSha256 => "server_nonce_hkdf_sha256",
            Self::SecWebsocketKeySha256 => "sec_websocket_key_sha256",
        }
    }
}

impl<'de> Deserialize<'de> for TokenBindingScheme {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let token = raw.trim();
        if token.eq_ignore_ascii_case("server_nonce_hkdf_sha256")
            || token.eq_ignore_ascii_case("ServerNonceHkdfSha256")
        {
            Ok(Self::ServerNonceHkdfSha256)
        } else if token.eq_ignore_ascii_case("sec_websocket_key_sha256")
            || token.eq_ignore_ascii_case("SecWebsocketKeySha256")
        {
            Ok(Self::SecWebsocketKeySha256)
        } else {
            Err(serde::de::Error::custom(format!(
                "invalid token binding scheme '{raw}', expected: server_nonce_hkdf_sha256"
            )))
        }
    }
}

impl fmt::Display for TokenBindingScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Server-fresh material sent immediately after a token-bound upgrade.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenBindingChallenge {
    pub version: u8,
    pub scheme: TokenBindingScheme,
    pub nonce: String,
    pub first_sequence: u64,
}

/// Proof object embedded in every token-bound client message.
#[derive(Clone, Serialize, Deserialize)]
pub struct TokenBindingProof {
    pub version: u8,
    pub scheme: TokenBindingScheme,
    pub sequence: u64,
    pub signature: String,
    #[serde(default)]
    pub fingerprint: Option<String>,
}

// The proof signature authenticates a frame and must not appear in diagnostics.
impl fmt::Debug for TokenBindingProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenBindingProof")
            .field("version", &self.version)
            .field("scheme", &self.scheme)
            .field("sequence", &self.sequence)
            .finish_non_exhaustive()
    }
}

/// Versioned binary client-frame envelope. The payload is the exact legacy
/// binary game-data bytes; only token-bound connections use this outer frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenBoundBinaryFrame {
    pub token_binding: TokenBindingProof,
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum TokenBindingError {
    #[error("missing Sec-WebSocket-Key header")]
    MissingHandshakeKey,
    #[error("invalid Sec-WebSocket-Key header")]
    InvalidHandshakeKey,
    #[error("unable to derive token binding key")]
    KeyDerivation,
    #[error("unsupported token binding scheme: {0:?}")]
    UnsupportedScheme(TokenBindingScheme),
    #[error("unsupported token binding proof version: {0}")]
    UnsupportedVersion(u8),
    #[error("invalid token binding sequence: expected {expected}, received {received}")]
    InvalidSequence { expected: u64, received: u64 },
    #[error("token binding sequence space exhausted")]
    SequenceExhausted,
    #[error("invalid token binding signature encoding: {0}")]
    InvalidSignatureEncoding(String),
    #[error("token binding signature mismatch")]
    InvalidSignature,
    #[error("client fingerprint required but missing")]
    MissingClientFingerprint,
    #[error("client fingerprint mismatch")]
    FingerprintMismatch,
    #[error("client fingerprint metadata missing on server")]
    MissingServerFingerprint,
}

/// Per-connection token-binding state derived from the client handshake key and
/// the server's fresh challenge. The sequence frontier is shared by JSON and
/// binary frames, making replay and reordering fail before application logic.
#[derive(Clone)]
pub struct ActiveTokenBinding {
    secret: Arc<[u8]>,
    expected_sequence: Arc<Mutex<u128>>,
    pub scheme: TokenBindingScheme,
    pub require_fingerprint: bool,
}

// Never format the derived session key or acquire the sequence lock for diagnostics.
impl fmt::Debug for ActiveTokenBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActiveTokenBinding")
            .field("scheme", &self.scheme)
            .field("require_fingerprint", &self.require_fingerprint)
            .finish_non_exhaustive()
    }
}

impl ActiveTokenBinding {
    pub fn new(secret: Arc<[u8]>, scheme: TokenBindingScheme, require_fingerprint: bool) -> Self {
        Self {
            secret,
            expected_sequence: Arc::new(Mutex::new(1)),
            scheme,
            require_fingerprint,
        }
    }

    pub fn secret(&self) -> &[u8] {
        self.secret.as_ref()
    }

    pub fn verify(
        &self,
        proof: &TokenBindingProof,
        domain: &[u8],
        payload: &[u8],
        fingerprint: Option<&str>,
    ) -> Result<(), TokenBindingError> {
        if proof.version != TOKEN_BINDING_VERSION {
            return Err(TokenBindingError::UnsupportedVersion(proof.version));
        }
        if proof.scheme != self.scheme {
            return Err(TokenBindingError::UnsupportedScheme(proof.scheme));
        }
        let fingerprint = if self.require_fingerprint {
            let expected = fingerprint.ok_or(TokenBindingError::MissingServerFingerprint)?;
            let provided = proof
                .fingerprint
                .as_deref()
                .ok_or(TokenBindingError::MissingClientFingerprint)?;
            if !super::constant_time_eq(expected, provided) {
                return Err(TokenBindingError::FingerprintMismatch);
            }
            // Only the server-verified certificate identity may extend the MAC.
            Some(expected)
        } else {
            None
        };

        let mut expected_sequence = self
            .expected_sequence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let expected = u64::try_from(*expected_sequence)
            .ok()
            .filter(|expected| *expected <= TOKEN_BINDING_MAX_SAFE_INTEGER)
            .ok_or(TokenBindingError::SequenceExhausted)?;
        if proof.sequence != expected {
            return Err(TokenBindingError::InvalidSequence {
                expected,
                received: proof.sequence,
            });
        }

        verify_hmac(self.secret(), domain, payload, proof, fingerprint)?;
        *expected_sequence = expected_sequence
            .checked_add(1)
            .ok_or(TokenBindingError::SequenceExhausted)?;
        Ok(())
    }

    /// Verify the trailing tag of a token-bound compact frame (#2049) and
    /// return the frame bytes before the tag.
    ///
    /// The tag signs the next value of the sequence that JSON and binary
    /// proofs share; the frame does not carry it. A verified frame advances
    /// the sequence by one, and a refused frame does not. In fingerprint mode
    /// the server's certificate fingerprint ends the tag input.
    pub fn verify_compact<'a>(
        &self,
        tagged_frame: &'a [u8],
        fingerprint: Option<&str>,
    ) -> Result<&'a [u8], TokenBindingError> {
        let fingerprint = if self.require_fingerprint {
            Some(fingerprint.ok_or(TokenBindingError::MissingServerFingerprint)?)
        } else {
            None
        };
        let mut expected_sequence = self
            .expected_sequence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let expected = u64::try_from(*expected_sequence)
            .ok()
            .filter(|expected| *expected <= TOKEN_BINDING_MAX_SAFE_INTEGER)
            .ok_or(TokenBindingError::SequenceExhausted)?;
        let frame =
            verify_compact_token_binding_tag(self.secret(), expected, tagged_frame, fingerprint)?;
        *expected_sequence = expected_sequence
            .checked_add(1)
            .ok_or(TokenBindingError::SequenceExhausted)?;
        Ok(frame)
    }
}

fn verify_hmac(
    secret: &[u8],
    domain: &[u8],
    payload: &[u8],
    proof: &TokenBindingProof,
    fingerprint: Option<&str>,
) -> Result<(), TokenBindingError> {
    type HmacSha256 = Hmac<Sha256>;
    let mut mac =
        HmacSha256::new_from_slice(secret).map_err(|_| TokenBindingError::InvalidHandshakeKey)?;
    mac.update(domain);
    mac.update(&proof.sequence.to_be_bytes());
    mac.update(payload);
    if let Some(fingerprint) = fingerprint {
        mac.update(fingerprint.as_bytes());
    }
    let signature = BASE64_STANDARD
        .decode(proof.signature.as_bytes())
        .map_err(|err| TokenBindingError::InvalidSignatureEncoding(err.to_string()))?;
    mac.verify_slice(&signature)
        .map_err(|_| TokenBindingError::InvalidSignature)
}

/// HMAC-SHA-256 over the compact tag input: the compact domain, the
/// big-endian sequence, the frame bytes before the tag, then the fingerprint
/// hex in fingerprint mode.
fn compact_tag_mac(
    secret: &[u8],
    sequence: u64,
    frame: &[u8],
    fingerprint: Option<&str>,
) -> Result<Hmac<Sha256>, TokenBindingError> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret)
        .map_err(|_| TokenBindingError::InvalidHandshakeKey)?;
    mac.update(TOKEN_BINDING_COMPACT_DOMAIN);
    mac.update(&sequence.to_be_bytes());
    mac.update(frame);
    if let Some(fingerprint) = fingerprint {
        mac.update(fingerprint.as_bytes());
    }
    Ok(mac)
}

/// Compute the 16-byte tag that a client appends to a token-bound compact
/// frame (#2049).
///
/// `frame` is every byte before the tag. `sequence` is the next value of the
/// connection's shared token-binding counter; it is not sent. `fingerprint`
/// is the client certificate fingerprint hex in fingerprint mode.
pub fn compact_token_binding_tag(
    secret: &[u8],
    sequence: u64,
    frame: &[u8],
    fingerprint: Option<&str>,
) -> Result<[u8; TOKEN_BINDING_COMPACT_TAG_LEN], TokenBindingError> {
    let full = compact_tag_mac(secret, sequence, frame, fingerprint)?
        .finalize()
        .into_bytes();
    let mut tag = [0_u8; TOKEN_BINDING_COMPACT_TAG_LEN];
    for (slot, byte) in tag.iter_mut().zip(full.iter()) {
        *slot = *byte;
    }
    Ok(tag)
}

/// Check the trailing tag of a token-bound compact frame in constant time
/// and return the frame bytes before the tag (#2049).
///
/// A frame shorter than the tag, or any changed bit, gives
/// [`TokenBindingError::InvalidSignature`]. This function does not advance a
/// sequence counter; the caller owns it.
pub fn verify_compact_token_binding_tag<'a>(
    secret: &[u8],
    sequence: u64,
    tagged_frame: &'a [u8],
    fingerprint: Option<&str>,
) -> Result<&'a [u8], TokenBindingError> {
    let body_len = tagged_frame
        .len()
        .checked_sub(TOKEN_BINDING_COMPACT_TAG_LEN)
        .ok_or(TokenBindingError::InvalidSignature)?;
    let (frame, tag) = tagged_frame
        .split_at_checked(body_len)
        .ok_or(TokenBindingError::InvalidSignature)?;
    // `verify_truncated_left` accepts any tag length from 1 to 32 bytes; the
    // split above fixes it at 16.
    compact_tag_mac(secret, sequence, frame, fingerprint)?
        .verify_truncated_left(tag)
        .map_err(|_| TokenBindingError::InvalidSignature)?;
    Ok(frame)
}

fn decode_handshake_key(raw_key: &str) -> Result<Vec<u8>, TokenBindingError> {
    if raw_key.trim().is_empty() {
        return Err(TokenBindingError::MissingHandshakeKey);
    }
    let decoded = BASE64_STANDARD
        .decode(raw_key.as_bytes())
        .map_err(|_| TokenBindingError::InvalidHandshakeKey)?;
    if decoded.len() != 16 {
        return Err(TokenBindingError::InvalidHandshakeKey);
    }
    Ok(decoded)
}

/// Legacy derivation retained for source compatibility. Negotiation rejects
/// this scheme because it contains no server freshness.
pub fn derive_session_secret(raw_key: &str) -> Result<Arc<[u8]>, TokenBindingError> {
    Ok(Arc::from(decode_handshake_key(raw_key)?.into_boxed_slice()))
}

/// Derive a 256-bit connection key from both endpoints' handshake material.
///
/// `raw_key` is the standard-Base64 16-byte `Sec-WebSocket-Key` for HTTP/1.1
/// or `x-signalfish-token-binding-key` for HTTP/2 extended CONNECT.
pub fn derive_server_nonce_secret(
    raw_key: &str,
    server_nonce: &[u8],
) -> Result<Arc<[u8]>, TokenBindingError> {
    let client_key = decode_handshake_key(raw_key)?;
    if server_nonce.len() != 32 {
        return Err(TokenBindingError::KeyDerivation);
    }
    let hkdf = Hkdf::<Sha256>::new(Some(server_nonce), &client_key);
    let mut output = [0_u8; 32];
    hkdf.expand(TOKEN_BINDING_HKDF_INFO, &mut output)
        .map_err(|_| TokenBindingError::KeyDerivation)?;
    Ok(Arc::from(output))
}
