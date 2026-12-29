//! Ephemeral TURN credential minting (Protocol v3).
//!
//! Implements the coturn REST API (a.k.a. "long-term credential") scheme: the
//! static authentication secret (`turnserver --use-auth-secret
//! --static-auth-secret=<secret>`) lives **only** on the server. Clients never
//! receive it; instead they receive a short-lived, per-player username/credential
//! pair derived from it:
//!
//! ```text
//! expiry_unix = now_unix + credential_ttl_secs
//! username    = "{expiry_unix}:{player_id}"
//! credential  = base64_standard( HMAC_SHA1( static_auth_secret, username ) )
//! ```
//!
//! The core [`mint_turn_credentials`] function is **pure**: the caller supplies
//! `expiry_unix`, so minting is deterministic and vector-testable (the time source
//! is held at the emit site so all members of one finalize share an expiry). The
//! HMAC-SHA1 building block is pinned against RFC 2202 Test Case 2 in the tests.
//!
//! This module also hosts [`build_ice_servers`], the pure helper that turns a
//! [`TurnConfig`] into the per-recipient TURN-derived ICE entries, keeping
//! `session_policy.rs` focused on selection.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};

use crate::config::TurnConfig;
use crate::protocol::{IceServer, PlayerId};

/// HMAC-SHA1 over a server secret, as used by the coturn REST API scheme.
type HmacSha1 = Hmac<sha1::Sha1>;

/// A minted, short-lived TURN credential pair handed to a single client.
///
/// `username` embeds the expiry and the player id (`"{expiry}:{player_id}"`);
/// `credential` is the base64 of `HMAC-SHA1(static_auth_secret, username)`. coturn
/// recomputes the same HMAC server-side to authenticate the client, and rejects the
/// pair once `expiry` has passed.
#[derive(Clone, PartialEq, Eq)]
pub struct TurnCredentials {
    /// `"{expiry_unix}:{player_id}"` — the coturn REST username.
    pub username: String,
    /// `base64( HMAC-SHA1( static_auth_secret, username ) )`.
    pub credential: String,
}

// The minted password remains available to the caller, but not to Debug output.
impl std::fmt::Debug for TurnCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnCredentials")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// Compute `base64_standard( HMAC-SHA1( key, msg ) )`.
///
/// The building block of the coturn REST scheme, factored out so it can be pinned
/// against the RFC 2202 HMAC-SHA1 test vectors. `None` is a refuse-to-mint
/// signal for an unusable MAC key — never an empty credential. In practice
/// HMAC accepts a key of any length (`new_from_slice` is infallible for
/// `Hmac`), so this cannot fail today; the empty-key degenerate case is
/// guarded at the config layer
/// ([`TurnConfig::validate`](crate::config::TurnConfig::validate) rejects an empty
/// secret when TURN is enabled), not by silently emitting garbage.
#[must_use]
fn hmac_sha1_base64(key: &[u8], msg: &[u8]) -> Option<String> {
    let mut mac = HmacSha1::new_from_slice(key).ok()?;
    mac.update(msg);
    Some(BASE64.encode(mac.finalize().into_bytes()))
}

/// Mint a coturn REST TURN credential pair for `player_id`, valid until
/// `expiry_unix` (the coturn REST credential contract in `docs/deployment-turn.md`).
///
/// Pure and deterministic: the same `(static_auth_secret, player_id, expiry_unix)`
/// always yields the same pair. Returns `None` only when the credential could not
/// be derived (an unusable MAC key) — the caller must then withhold the whole
/// TURN entry rather than advertise a pair coturn would always reject.
/// The time source is intentionally **not** read here — the caller captures
/// `now` once and passes `expiry_unix = now + ttl` — so all members finalized
/// together share one expiry and the function is unit-testable against fixed
/// vectors.
#[must_use]
pub fn mint_turn_credentials(
    static_auth_secret: &str,
    player_id: PlayerId,
    expiry_unix: i64,
) -> Option<TurnCredentials> {
    let username = format!("{expiry_unix}:{player_id}");
    let credential = hmac_sha1_base64(static_auth_secret.as_bytes(), username.as_bytes())?;
    Some(TurnCredentials {
        username,
        credential,
    })
}

/// Compute the expiry timestamp `now_unix + ttl_secs`, saturating on overflow.
///
/// A thin convenience for the emit site, kept separate from the pure
/// [`mint_turn_credentials`] so the latter stays deterministic. `ttl_secs` is a
/// `u64` (config type); the addition saturates at [`i64::MAX`] rather than wrapping
/// into the past, so a pathological TTL can never mint an already-expired (or
/// negative-expiry) credential.
#[must_use]
pub fn turn_expiry_unix(now_unix: i64, ttl_secs: u64) -> i64 {
    i64::try_from(ttl_secs)
        .ok()
        .and_then(|ttl| now_unix.checked_add(ttl))
        .unwrap_or(i64::MAX)
}

/// Build the TURN-derived ICE entries contributed by `turn` for `player_id`
/// (the session-selection `build_ice_servers` path).
///
/// Returns **only** the entries the `[turn]` block contributes — the caller
/// prepends the operator's static `session.ice_servers` list (preserved verbatim
/// for back-compat). The result is, in order:
///
/// 1. one credential-less STUN [`IceServer`] carrying every `turn.stun_urls`
///    entry, when that list is non-empty (public STUN needs no auth); then
/// 2. when `turn.enabled` and `turn.urls` is non-empty: one TURN [`IceServer`]
///    whose `username`/`credential` are freshly minted for `player_id` (so each
///    recipient gets a distinct, time-limited pair embedding their own id).
///
/// TURN is fully self-hosted — the credential is computed locally from the
/// operator's `static_auth_secret`; no third-party cloud is ever contacted. A
/// disabled block, or an enabled block with no `urls`, contributes no TURN entry
/// — yielding only public STUN, which is the TURN contract's "disabled ⇒ STUN only"
/// acceptance.
///
/// `now_unix` is the single timestamp captured once per `emit_session_plan` call,
/// so every member of one finalize shares the same expiry.
#[must_use]
pub fn build_ice_servers(turn: &TurnConfig, player_id: PlayerId, now_unix: i64) -> Vec<IceServer> {
    let mut servers = Vec::new();

    // Public STUN is always credential-less and is advertised whenever configured,
    // independent of `enabled` (it costs nothing and needs no secret).
    if !turn.stun_urls.is_empty() {
        servers.push(IceServer {
            urls: turn.stun_urls.clone(),
            username: None,
            credential: None,
        });
    }

    if turn.enabled && !turn.urls.is_empty() {
        let expiry_unix = turn_expiry_unix(now_unix, turn.credential_ttl_secs);
        // Fail closed: if the credential cannot be derived, withhold the whole
        // TURN entry (the client still gets STUN and the operator's static ICE
        // list) instead of advertising a username/credential pair that coturn
        // would always reject.
        if let Some(minted) =
            mint_turn_credentials(&turn.static_auth_secret, player_id, expiry_unix)
        {
            servers.push(IceServer {
                urls: turn.urls.clone(),
                username: Some(minted.username),
                credential: Some(minted.credential),
            });
        }
    }

    servers
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "turn_credentials_tests.rs"]
mod tests;
