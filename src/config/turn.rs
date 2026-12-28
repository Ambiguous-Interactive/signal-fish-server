//! TURN / STUN ICE-server configuration (Protocol v3).
//!
//! Drives the ICE servers emitted into a WebRTC `SessionPlan`. TURN is **fully
//! self-hosted**: the server self-mints short-lived, per-player coturn REST
//! credentials from [`static_auth_secret`](TurnConfig::static_auth_secret)
//! (coturn `--use-auth-secret`). The secret never leaves the server; clients
//! receive only the expiring username/credential pair (see
//! [`crate::security::mint_turn_credentials`]). No third-party cloud is ever
//! contacted and no external credentials are required — the operator runs their
//! own coturn (see `docs/deployment-turn.md`).
//!
//! The whole block is inert when [`enabled`](TurnConfig::enabled) is `false`
//! (default): only the configured public `stun_urls` are advertised, keeping the
//! zero-dependency, relay-floor posture out of the box.

use serde::{Deserialize, Serialize};

use super::ice_url;

/// Default public STUN servers advertised even when TURN is disabled.
fn default_stun_urls() -> Vec<String> {
    vec!["stun:stun.l.google.com:19302".to_string()]
}

/// Default TURN credential lifetime (1 hour).
const fn default_credential_ttl_secs() -> u64 {
    3600
}

/// Upper bound for [`TurnConfig::credential_ttl_secs`] (24 hours).
///
/// The whole credential scheme is "short-lived, per-player, individually
/// expiring" (`docs/deployment-turn.md`): coturn rejects a pair once the
/// embedded expiry passes, which is what bounds the blast radius of a leaked
/// credential. The mint saturates at `i64::MAX` on overflow rather than
/// wrapping into the past, so an unbounded TTL (a typo like `u64::MAX`) would
/// mint credentials that never expire — the exact property the scheme exists
/// to prevent. 24 hours is 24x the default and comfortably above any game
/// session, while keeping the lifetime genuinely bounded.
pub const MAX_CREDENTIAL_TTL_SECS: u64 = 24 * 60 * 60;

/// ICE / TURN configuration (`[turn]` in `docs/configuration.md`).
///
/// Self-hosted only: when [`enabled`](Self::enabled), the server mints coturn
/// REST credentials for an operator-run TURN server. There is no managed /
/// third-party-cloud mode.
#[derive(Deserialize, Serialize, Clone)]
pub struct TurnConfig {
    /// Whether TURN credentials are minted and advertised. When `false` (default),
    /// only [`stun_urls`](Self::stun_urls) are advertised and no secret is required.
    #[serde(default)]
    pub enabled: bool,
    /// coturn `--static-auth-secret` (server-only). Required when
    /// [`enabled`](Self::enabled); never sent to clients.
    #[serde(default)]
    pub static_auth_secret: String,
    /// TURN server URLs, e.g. `["turn:turn.example.com:3478"]`. Required (non-empty)
    /// when [`enabled`](Self::enabled).
    #[serde(default)]
    pub urls: Vec<String>,
    /// Public STUN URLs advertised regardless of [`enabled`](Self::enabled).
    #[serde(default = "default_stun_urls")]
    pub stun_urls: Vec<String>,
    /// Lifetime (seconds) of a minted TURN credential. Must be `> 0` and at
    /// most [`MAX_CREDENTIAL_TTL_SECS`] (24 hours) when enabled.
    #[serde(default = "default_credential_ttl_secs")]
    pub credential_ttl_secs: u64,
}

// Debug preserves configuration metadata and omits the stored credential.
impl std::fmt::Debug for TurnConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnConfig")
            .field("enabled", &self.enabled)
            .field("urls", &self.urls)
            .field("stun_urls", &self.stun_urls)
            .field("credential_ttl_secs", &self.credential_ttl_secs)
            .finish_non_exhaustive()
    }
}

impl Default for TurnConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            static_auth_secret: String::new(),
            urls: Vec::new(),
            stun_urls: default_stun_urls(),
            credential_ttl_secs: default_credential_ttl_secs(),
        }
    }
}

impl TurnConfig {
    /// Validate the TURN configuration.
    ///
    /// URL hygiene is checked unconditionally: every entry in
    /// [`urls`](Self::urls) and [`stun_urls`](Self::stun_urls) must be non-blank
    /// (whitespace-only is rejected with an indexed message), because the URLs are
    /// propagated verbatim to clients and a blank entry would break client-side
    /// `RTCIceServer` parsing. For the same reason, schemes are checked
    /// unconditionally too: `urls` entries must start with `turn:`/`turns:` and
    /// `stun_urls` entries with `stun:`/`stuns:` — case-insensitively (URI
    /// schemes are case-insensitive, RFC 3986 §3.1) and with a non-whitespace
    /// remainder after the colon. Exact-duplicate URLs anywhere in the block
    /// only warn (clients tolerate repeated entries — the warn-but-succeed
    /// stance).
    ///
    /// When [`enabled`](Self::enabled):
    /// - [`credential_ttl_secs`](Self::credential_ttl_secs) must be `> 0` (a
    ///   zero-lifetime credential is dead on arrival) and at most
    ///   [`MAX_CREDENTIAL_TTL_SECS`] (24 hours — the mint's overflow
    ///   saturation would otherwise turn a pathological TTL into effectively
    ///   never-expiring credentials);
    /// - a non-blank [`static_auth_secret`](Self::static_auth_secret) **and** at
    ///   least one [`urls`](Self::urls) entry are required (a self-hosted TURN
    ///   deployment needs both — the secret to mint credentials, the URL to reach
    ///   coturn).
    ///
    /// When disabled the block is inert; only the URL-hygiene checks apply (so a
    /// stray blank URL in a disabled block is still flagged).
    #[must_use = "validation result must be checked; a malformed TURN config is an error"]
    pub fn validate(&self) -> anyhow::Result<()> {
        for (index, url) in self.urls.iter().enumerate() {
            if url.trim().is_empty() {
                anyhow::bail!("turn.urls[{index}] must not be blank");
            }
            if let Err(reason) = ice_url::check_url_scheme(url, ice_url::TURN_SCHEMES) {
                anyhow::bail!("turn.urls[{index}] {reason}");
            }
        }
        for (index, url) in self.stun_urls.iter().enumerate() {
            if url.trim().is_empty() {
                anyhow::bail!("turn.stun_urls[{index}] must not be blank");
            }
            if let Err(reason) = ice_url::check_url_scheme(url, ice_url::STUN_SCHEMES) {
                anyhow::bail!("turn.stun_urls[{index}] {reason}");
            }
        }
        ice_url::warn_on_duplicate_urls(
            "turn",
            self.urls
                .iter()
                .chain(self.stun_urls.iter())
                .map(String::as_str),
        );

        if !self.enabled {
            return Ok(());
        }

        if self.credential_ttl_secs == 0 {
            anyhow::bail!("turn.credential_ttl_secs must be greater than 0 when turn is enabled");
        }
        if self.credential_ttl_secs > MAX_CREDENTIAL_TTL_SECS {
            anyhow::bail!(
                "turn.credential_ttl_secs must be at most {MAX_CREDENTIAL_TTL_SECS} (24 hours) \
                 when turn is enabled: TURN credentials are short-lived by design, and an \
                 effectively never-expiring credential defeats the bounded-lifetime property \
                 the mint relies on"
            );
        }

        if self.static_auth_secret.trim().is_empty() {
            anyhow::bail!(
                "turn.static_auth_secret must be set when turn is enabled \
                 (it is the coturn --static-auth-secret)"
            );
        }
        if self.urls.is_empty() {
            anyhow::bail!("turn.urls must list at least one TURN server when turn is enabled");
        }

        Ok(())
    }
}

#[cfg(all(test, signal_fish_repository_tests))]
#[path = "turn_tests.rs"]
mod tests;
