//! Optional tenant `connect_token` verification (issue #517).
//!
//! The `Authenticate` handshake is accounting, not authentication: any client
//! can replay a public `app_id`. Hosted multi-tenant deployments can require a
//! second, signed field — `connect_token` — minted by the operator's control
//! plane with an Ed25519 private key. This server verifies the signature
//! against one configured public key; the private key never reaches this
//! process, so verification is stateless (no callouts, no store) and fits the
//! zero-dependency runtime contract.
//!
//! # Wire format
//!
//! ```text
//! token   = "sfct_v1" "." payload_b64 "." signature_b64
//! payload = UTF-8 JSON {"app_id": string, "exp": i64, "nonce": string}
//! ```
//!
//! Both base64 encodings are URL-safe without padding. The signature is a
//! 64-byte Ed25519 signature (RFC 8032) over the exact ASCII bytes of
//! `"sfct_v1." ++ payload_b64` — the encoded form is signed, so no JSON
//! canonicalization exists anywhere in the contract.
//!
//! # Verification order
//!
//! Encoding parse, signature, expiry (`exp > now`), TTL ceiling, then
//! `app_id` equality with the presented `app_id`. Every failure is reported
//! as the single `CONNECT_TOKEN_INVALID` error code on the wire; the reason
//! is only in the human-readable `error` string, which never quotes token
//! material.
//!
//! # Replay policy (accepted, issue #517)
//!
//! The server is stateless and does no single-use tracking. A token is valid
//! until `exp`, so a leaked token replays until expiry — accepted over TLS.
//! The server additionally refuses tokens whose remaining validity exceeds
//! `CONNECT_TOKEN_MAX_TTL_SECS` (plus a fixed clock-skew allowance), which
//! bounds remaining validity at verification, not time since minting. The
//! signed `nonce` gives the control plane an anchor for optional single-use
//! enforcement at its edge.

use std::sync::{Arc, RwLock};

use base64::engine::general_purpose::{
    STANDARD as BASE64_STANDARD, URL_SAFE as BASE64_URL_SAFE,
    URL_SAFE_NO_PAD as BASE64_URL_SAFE_NO_PAD,
};
use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use thiserror::Error;

/// Wire format version prefix. A future format change mints under a new
/// prefix; this server rejects unknown prefixes instead of guessing.
pub const CONNECT_TOKEN_PREFIX: &str = "sfct_v1";

/// Maximum remaining token validity the server accepts: the ratified #517 replay
/// policy. A minter may set a shorter `exp`; a longer one is refused so the
/// remaining validity stays bounded at verification. No issue-time claim
/// bounds the token's age.
pub const CONNECT_TOKEN_MAX_TTL_SECS: i64 = 300;

/// Fixed clock-skew allowance applied to the TTL ceiling only (not to
/// expiry): a minter that sets `exp = issued + 300` is not failed by a few
/// seconds of server/minter clock divergence, while an absurd validity
/// window still fails.
pub const CONNECT_TOKEN_CLOCK_SKEW_SECS: i64 = 60;

/// Compile-time acceptance ceiling: max TTL plus skew (300 + 60 = 360).
/// Written as a literal so the addition is compile-time checkable and the
/// runtime check needs no arithmetic; the pairing is pinned by
/// `ttl_ceiling_constant_tracks_the_two_policy_constants`.
const CONNECT_TOKEN_MAX_REMAINING_SECS: i128 = 360;

/// Largest accepted encoded token. The payload is bounded by the token cap
/// itself (a 2048-byte token leaves ~1.9 KiB for the JSON), and acceptance
/// additionally requires byte-equality between the signed `app_id` and the
/// presented (allowlist-length-capped) `app_id`, so a handshake never
/// buffers an unbounded credential string just to reject it.
pub const CONNECT_TOKEN_MAX_ENCODED_LENGTH: usize = 2048;

/// Largest accepted `nonce` byte length. The nonce is opaque to this server
/// (single-use enforcement lives at the control plane); the cap only bounds
/// payload size.
const CONNECT_TOKEN_MAX_NONCE_LENGTH: usize = 128;

/// Signed token payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectTokenClaims {
    /// App identity the token was minted for; must equal the presented
    /// `app_id` byte-for-byte.
    pub app_id: String,
    /// Expiry as Unix seconds (UTC). Validity requires `exp > now`.
    pub exp: i64,
    /// Minter-chosen opaque value; single-use enforcement is the control
    /// plane's option, never this server's.
    pub nonce: String,
}

/// Failure to verify one presented connect token. The wire always maps every
/// variant to `ErrorCode::ConnectTokenInvalid`; the `Display` strings are the
/// per-connection `error` text and never quote token material.
#[derive(Debug, Error)]
pub enum ConnectTokenError {
    /// A token was presented but no verification key is configured. Fail
    /// closed: a client that expects credentials to matter must not be
    /// silently downgraded to public-label semantics.
    #[error("connect token rejected: the server has no verification key configured")]
    NoKeyConfigured,
    #[error("connect token rejected: malformed token encoding")]
    Malformed,
    #[error("connect token rejected: signature verification failed")]
    InvalidSignature,
    #[error("connect token rejected: token expired")]
    Expired,
    #[error(
        "connect token rejected: validity window exceeds the server maximum of \
         {CONNECT_TOKEN_MAX_TTL_SECS} seconds plus a {CONNECT_TOKEN_CLOCK_SKEW_SECS} second \
         clock-skew allowance"
    )]
    TtlTooLong,
    #[error("connect token rejected: token was minted for a different app id")]
    AppIdMismatch,
}

/// Failure to load a configured verification key (startup or SIGHUP reload).
#[derive(Debug, Error)]
pub enum ConnectTokenKeyError {
    #[error("security.connect_token.public_key must be base64 (standard or URL-safe) of a 32-byte Ed25519 public key: {0}")]
    InvalidEncoding(String),
    #[error(
        "security.connect_token.public_key must decode to exactly 32 bytes (an Ed25519 \
         public key); got {0} bytes"
    )]
    InvalidLength(usize),
    /// Low-order points do not establish a signing identity.
    #[error("security.connect_token.public_key must not be a weak Ed25519 key")]
    WeakKey,
}

/// The signed payload's on-disk (on-wire) JSON shape. Unknown keys are
/// tolerated: the signature binds the exact encoded bytes, so a minter may
/// add fields for its own edge enforcement without breaking this parse.
#[derive(Debug, Deserialize)]
struct ConnectTokenPayload {
    app_id: String,
    exp: i64,
    nonce: String,
}

/// One configured verification key. Immutable after construction, so it can
/// be shared freely through an [`Arc`] snapshot.
#[derive(Debug, Clone)]
pub struct ConnectTokenVerifier {
    key: VerifyingKey,
}

impl ConnectTokenVerifier {
    /// Build a verifier from the base64-encoded 32-byte public key that
    /// operators configure under `security.connect_token.public_key`.
    ///
    /// Accepts standard (padded) or URL-safe base64 so the same key can be
    /// pasted from either a cloud CLI or a PEM-less export; the decoded bytes
    /// must be exactly 32 and represent a non-weak Ed25519 key.
    pub fn from_encoded_key(encoded: &str) -> Result<Self, ConnectTokenKeyError> {
        let trimmed = encoded.trim();
        let decoded = BASE64_STANDARD
            .decode(trimmed)
            .or_else(|_| BASE64_URL_SAFE_NO_PAD.decode(trimmed))
            .or_else(|_| BASE64_URL_SAFE.decode(trimmed))
            .map_err(|error| ConnectTokenKeyError::InvalidEncoding(error.to_string()))?;
        if decoded.len() != 32 {
            return Err(ConnectTokenKeyError::InvalidLength(decoded.len()));
        }
        let key_len = decoded.len();
        let bytes: [u8; 32] = <[u8; 32]>::try_from(decoded)
            .map_err(|_| ConnectTokenKeyError::InvalidLength(key_len))?;
        let key = VerifyingKey::from_bytes(&bytes)
            .map_err(|error| ConnectTokenKeyError::InvalidEncoding(error.to_string()))?;
        if key.is_weak() {
            return Err(ConnectTokenKeyError::WeakKey);
        }
        Ok(Self { key })
    }

    /// Verify one presented token against this key at `now_unix_secs`.
    ///
    /// Order follows the ratified #517 design: encoding parse, signature,
    /// expiry, TTL ceiling, `app_id` equality. `presented_app_id` is the
    /// already-allowlisted `Authenticate.app_id`.
    pub fn verify(
        &self,
        token: &str,
        presented_app_id: &str,
        now_unix_secs: i64,
    ) -> Result<ConnectTokenClaims, ConnectTokenError> {
        let (payload_bytes, signed_bytes, signature_bytes) = split_token(token)?;

        let signature =
            Signature::from_slice(&signature_bytes).map_err(|_| ConnectTokenError::Malformed)?;
        self.key
            .verify_strict(signed_bytes, &signature)
            .map_err(|_| ConnectTokenError::InvalidSignature)?;

        // Derived struct deserialization also accepts positional arrays.
        // The signed claims contract requires an object; serde still checks
        // its full syntax, field types, and duplicate known fields below.
        if !payload_bytes.trim_ascii_start().starts_with(b"{") {
            return Err(ConnectTokenError::Malformed);
        }
        let payload: ConnectTokenPayload =
            serde_json::from_slice(&payload_bytes).map_err(|_| ConnectTokenError::Malformed)?;
        // Field sanity before any policy check: a token minted with an empty
        // app id or an empty/oversized nonce is malformed regardless of what
        // the handshake presented.
        if payload.app_id.is_empty()
            || payload.nonce.is_empty()
            || payload.nonce.len() > CONNECT_TOKEN_MAX_NONCE_LENGTH
        {
            return Err(ConnectTokenError::Malformed);
        }

        // exp > now is the validity condition; the subtraction is total in
        // i128 and checked anyway, so an extreme minted `exp` cannot wrap
        // into a pass.
        let remaining = i128::from(payload.exp)
            .checked_sub(i128::from(now_unix_secs))
            .ok_or(ConnectTokenError::Expired)?;
        if remaining <= 0 {
            return Err(ConnectTokenError::Expired);
        }
        if remaining > CONNECT_TOKEN_MAX_REMAINING_SECS {
            return Err(ConnectTokenError::TtlTooLong);
        }

        // Constant-time comparison: cheap, and the payload's app id is
        // attacker-influenced material compared against an accounting key.
        if !super::constant_time_eq(&payload.app_id, presented_app_id) {
            return Err(ConnectTokenError::AppIdMismatch);
        }

        Ok(ConnectTokenClaims {
            app_id: payload.app_id,
            exp: payload.exp,
            nonce: payload.nonce,
        })
    }
}

/// Split an encoded token into (payload bytes, signed bytes, signature bytes).
fn split_token(token: &str) -> Result<(Vec<u8>, &[u8], Vec<u8>), ConnectTokenError> {
    if token.len() > CONNECT_TOKEN_MAX_ENCODED_LENGTH {
        return Err(ConnectTokenError::Malformed);
    }
    let mut parts = token.split('.');
    let prefix = parts.next().ok_or(ConnectTokenError::Malformed)?;
    let payload_b64 = parts.next().ok_or(ConnectTokenError::Malformed)?;
    let signature_b64 = parts.next().ok_or(ConnectTokenError::Malformed)?;
    if parts.next().is_some() || prefix != CONNECT_TOKEN_PREFIX {
        return Err(ConnectTokenError::Malformed);
    }
    if payload_b64.is_empty() || signature_b64.is_empty() {
        return Err(ConnectTokenError::Malformed);
    }
    let payload_bytes = BASE64_URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| ConnectTokenError::Malformed)?;
    // The signature covers the encoded payload segment exactly as presented:
    // "sfct_v1." ++ payload_b64, which is the token head through the second
    // dot. The split above validated exactly three parts, so the last dot is
    // the payload/signature boundary and everything before it is the signed
    // head.
    let head_end = token.rfind('.').ok_or(ConnectTokenError::Malformed)?;
    let signed_bytes = token
        .as_bytes()
        .get(..head_end)
        .ok_or(ConnectTokenError::Malformed)?;
    let signature_bytes = BASE64_URL_SAFE_NO_PAD
        .decode(signature_b64)
        .map_err(|_| ConnectTokenError::Malformed)?;
    Ok((payload_bytes, signed_bytes, signature_bytes))
}

/// The server-side holder for the configured verification key.
///
/// The key swaps atomically under a write lock (SIGHUP reload, issue #517);
/// each verification call clones the current [`Arc`] snapshot, so one call
/// never sees a half-swapped key. A handshake that straddles a reload
/// verifies against whatever key is installed when it reaches verification:
/// a token minted under a replaced key fails closed (retryable
/// `CONNECT_TOKEN_INVALID`) until the client presents a token under the new
/// key — the same direction as the app-ID allowlist reload.
#[derive(Debug, Default)]
pub struct ConnectTokenKeyState {
    verifier: RwLock<Option<Arc<ConnectTokenVerifier>>>,
}

impl ConnectTokenKeyState {
    /// Current key snapshot, if one is configured.
    #[must_use]
    pub fn current(&self) -> Option<Arc<ConnectTokenVerifier>> {
        self.verifier
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Swap the configured key, returning the replaced snapshot. `None`
    /// removes verification (tokens are refused while absent).
    pub fn replace(
        &self,
        verifier: Option<Arc<ConnectTokenVerifier>>,
    ) -> Option<Arc<ConnectTokenVerifier>> {
        let mut guard = self
            .verifier
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::replace(&mut guard, verifier)
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "connect_token_tests.rs"]
mod tests;
