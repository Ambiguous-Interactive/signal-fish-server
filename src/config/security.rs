//! Security and application-identification configuration types.

use super::defaults::{
    default_client_auth_mode, default_cors_origins, default_max_connection_info_bytes,
    default_max_connections, default_max_connections_per_ip, default_max_message_size,
    default_max_outbound_message_size, default_max_signal_bytes, default_origin_gate_header,
    default_require_auth, default_tls_lean_buffers, default_token_binding_subprotocol,
};
use crate::protocol::GameDataEncoding;
use crate::security::token_binding::TokenBindingScheme;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Security configuration.
///
/// Strict admission: unknown keys are rejected at startup
/// (`deny_unknown_fields`), so a typo'd security knob fails loudly instead of
/// silently substituting the default (issue #510).
#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SecurityConfig {
    /// Allowed HTTP CORS and browser WebSocket origins (comma-separated, or
    /// "*" for any). Origin-less native WebSocket clients remain compatible.
    #[serde(default = "default_cors_origins")]
    pub cors_origins: String,
    /// Require the public client `app_id` to match a configured application.
    ///
    /// This is an access/accounting allowlist, not credential authentication:
    /// shipped clients disclose their app IDs and no client secret is checked.
    #[serde(default = "default_require_auth")]
    #[serde(alias = "require_websocket_auth")]
    pub enforce_app_id_allowlist: bool,
    /// Enable authentication for metrics endpoint
    #[serde(default = "default_require_auth")]
    pub require_metrics_auth: bool,
    /// Authentication token for metrics endpoint (if required)
    #[serde(default)]
    pub metrics_auth_token: Option<String>,
    /// Maximum inbound WebSocket message size in bytes.
    ///
    /// Enforced twice, at two layers: messages over this value get a polite
    /// `MessageTooLarge` error frame from the application-level check, and the
    /// WebSocket upgrade itself caps frames/messages at `2 *
    /// max_message_size` so grossly oversized frames are killed at the
    /// transport layer before the server buffers them (the 2x headroom keeps
    /// the polite path the authority near the limit). Must be greater than 0.
    #[serde(default = "default_max_message_size")]
    pub max_message_size: usize,
    /// Maximum aggregate application payload, in bytes, of one outbound
    /// WebSocket text or binary message after protocol encoding and before
    /// WebSocket framing.
    ///
    /// The complete encoded message is checked before it is handed to the
    /// WebSocket sink, so transport fragmentation cannot bypass this limit.
    /// An oversized message is never partially written: the affected
    /// connection closes with WebSocket code 1009 instead. Must be in
    /// `1..=67108864` so every advertised value is portable.
    #[serde(default = "default_max_outbound_message_size")]
    pub max_outbound_message_size: usize,
    /// Maximum serialized size in bytes of a v3 `Signal` payload (the opaque
    /// `signal` value, measured as canonical JSON).
    ///
    /// Lives in `[security]` beside `max_message_size` because it bounds
    /// attacker-controlled payload *bytes* (a size cap), not a request *rate* —
    /// the per-connection signal rate limit stays in `[rate_limit].max_signals`.
    /// Must be `> 0` and must not exceed `max_message_size` (a larger value is
    /// dead config: such a frame is rejected by the frame cap first).
    #[serde(default = "default_max_signal_bytes")]
    pub max_signal_bytes: usize,
    /// Maximum serialized size in bytes of one self-declared peer-metadata
    /// entry (`ProvideConnectionInfo`, measured as canonical JSON).
    ///
    /// Lives in `[security]` beside `max_signal_bytes` because it bounds
    /// attacker-controlled payload *bytes*, not a request rate. The entry is
    /// stored and broadcast verbatim to every room member (`GameStarting`
    /// `peer_connections`, and room snapshots for v2 recipients), so an
    /// oversized entry shared by
    /// a full roster can push those aggregate payloads past
    /// `security.max_outbound_message_size` and close every recipient
    /// (issue #524). Must be `> 0`, must not exceed `max_message_size` (a
    /// larger value is dead config: such a frame is rejected by the frame cap
    /// first), and its product with `protocol.max_players_limit` must not
    /// exceed `max_outbound_message_size` (startup validation rejects it).
    #[serde(default = "default_max_connection_info_bytes")]
    pub max_connection_info_bytes: usize,
    /// Maximum concurrent connections per IP address.
    ///
    /// Sized to cover a full client behind one NAT egress (a 16-player
    /// session plus spectators and reconnect churn). Must be `> 0`: a zero
    /// cap rejects every registration with `IpLimitExceeded` (there is no
    /// "unlimited" convention here; a deliberate lockdown is expressed by
    /// shutting the listener down), and startup validation rejects it.
    #[serde(default = "default_max_connections_per_ip")]
    pub max_connections_per_ip: usize,
    /// Maximum concurrent connections server-wide.
    ///
    /// The per-IP cap bounds one source, but total ownership is that cap
    /// multiplied by the number of distinct source IPs. This ceiling bounds
    /// the whole server regardless of source spread. Must be `> 0`: a zero
    /// cap rejects every registration with `CapacityExceeded` (there is no
    /// "unlimited" convention; deliberate lockdown is expressed by shutting
    /// the listener down), and startup validation rejects it.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    /// Optional per-encoding game-data payload ceilings (issue #634).
    ///
    /// When absent, every encoding is bounded by `max_message_size` exactly as
    /// before and the wire shape of `ProtocolInfo` is unchanged. When present,
    /// each configured encoding's relayed payload (binary raw bytes, or the
    /// canonical JSON text measure on the text lane) is additionally bounded by
    /// its own cap at admission; unconfigured encodings keep the
    /// `max_message_size` cap. This lets a deployment cap compact opaque
    /// encodings (`rkyv`, `protobuf`) tighter than JSON without touching the
    /// global frame cap. A cap above `max_message_size` is dead config
    /// (rejected by the frame cap first) and fails startup; a zero cap rejects
    /// every frame for that encoding and fails startup.
    #[serde(default)]
    pub max_game_data_bytes: Option<GameDataBytesLimits>,
    /// Transport-level security configuration (TLS, mTLS, token binding scaffolding)
    #[serde(default)]
    pub transport: TransportSecurityConfig,
    /// Optional list of application IDs allowed to identify themselves.
    /// When empty and `enforce_app_id_allowlist` is false, all connections are
    /// accepted. When `enforce_app_id_allowlist` is true, only connections with
    /// an app_id matching one of these entries are accepted.
    #[serde(default)]
    #[serde(alias = "authorized_apps")]
    pub allowed_apps: Vec<AppRegistrationEntry>,
    /// Optional path to an external app-registry JSON file of the shape
    /// `{"apps": [<same entry shape as allowed_apps>]}` (issue #516).
    ///
    /// The file's entries are appended to [`Self::allowed_apps`] at config
    /// load time, so a deployment can keep the static bootstrap apps in the
    /// main config while an external provisioner (e.g. a control plane
    /// regenerating a read-only-mounted file) owns the live registry.
    /// Admission is fail-closed: when set, a missing, unreadable, or invalid
    /// file is a startup error — never a silent no-op. Duplicate `app_id`
    /// values between the two lists are rejected by startup validation.
    #[serde(default)]
    pub app_auth_path: Option<String>,
    /// Optional tenant `connect_token` verification (issue #517).
    ///
    /// When configured, `Authenticate` may carry a `connect_token` minted and
    /// Ed25519-signed by the deployment's control plane; the server verifies
    /// the signature against this public key after the app-ID allowlist
    /// resolves. The key is PUBLIC material (the matching private key stays
    /// in the control plane), so it needs no secret handling — the path
    /// option exists for mount/rotation convenience, not secrecy. When the
    /// block is absent, presented tokens are refused fail-closed and absent
    /// tokens keep the public-app_id semantics.
    #[serde(default)]
    pub connect_token: Option<ConnectTokenConfig>,
    /// Optional origin-header gate (#1975). Off by default.
    #[serde(default)]
    pub origin_gate: OriginGateConfig,
    /// Add the five security headers that the origin nginx sets to every
    /// HTTP response (#1994), so the server can face the CDN without it.
    /// Off by default.
    #[serde(default)]
    pub security_headers: bool,
}

// Debug preserves configuration metadata and omits the stored credential.
impl std::fmt::Debug for SecurityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecurityConfig")
            .field("cors_origins", &self.cors_origins)
            .field("enforce_app_id_allowlist", &self.enforce_app_id_allowlist)
            .field("require_metrics_auth", &self.require_metrics_auth)
            .field("max_message_size", &self.max_message_size)
            .field("max_outbound_message_size", &self.max_outbound_message_size)
            .field("max_signal_bytes", &self.max_signal_bytes)
            .field("max_connection_info_bytes", &self.max_connection_info_bytes)
            .field("max_connections_per_ip", &self.max_connections_per_ip)
            .field("max_connections", &self.max_connections)
            .field("max_game_data_bytes", &self.max_game_data_bytes)
            .field("transport", &self.transport)
            .field("allowed_apps", &self.allowed_apps)
            .field("app_auth_path", &self.app_auth_path)
            .field("connect_token", &self.connect_token)
            .field("origin_gate", &self.origin_gate)
            .field("security_headers", &self.security_headers)
            .finish_non_exhaustive()
    }
}

impl SecurityConfig {
    /// The server-global tenant-credential enforcement default (issue
    /// #574): `security.connect_token.required`. `false` when the block is
    /// absent (the flag lives inside it, so it cannot exist without a key).
    #[must_use]
    pub fn connect_token_required(&self) -> bool {
        self.connect_token
            .as_ref()
            .is_some_and(|connect_token| connect_token.required)
    }

    /// Whether any allowlist registration enforces the tenant credential
    /// per app (issue #574). Open mode never consults the registry, so the
    /// answer there is always `false` — per-app flags are inert without
    /// `enforce_app_id_allowlist`.
    #[must_use]
    pub fn any_app_requires_connect_token(&self) -> bool {
        self.enforce_app_id_allowlist
            && self
                .allowed_apps
                .iter()
                .any(|app| app.require_connect_token == Some(true))
    }

    /// The configured per-encoding game-data payload cap for `encoding`
    /// (issue #634), or `None` when the knob is absent or the encoding is
    /// not listed (both keep the `max_message_size` frame cap).
    #[must_use]
    pub fn game_data_byte_cap(&self, encoding: GameDataEncoding) -> Option<usize> {
        self.max_game_data_bytes
            .as_ref()
            .and_then(|limits| limits.cap_for(encoding))
    }
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            cors_origins: default_cors_origins(),
            enforce_app_id_allowlist: default_require_auth(),
            require_metrics_auth: default_require_auth(),
            metrics_auth_token: None,
            max_message_size: default_max_message_size(),
            max_outbound_message_size: default_max_outbound_message_size(),
            max_signal_bytes: default_max_signal_bytes(),
            max_connection_info_bytes: default_max_connection_info_bytes(),
            max_game_data_bytes: None,
            max_connections_per_ip: default_max_connections_per_ip(),
            max_connections: default_max_connections(),
            transport: TransportSecurityConfig::default(),
            allowed_apps: Vec::new(),
            app_auth_path: None,
            connect_token: None,
            origin_gate: OriginGateConfig::default(),
            security_headers: false,
        }
    }
}

/// The origin-header gate (#1975).
///
/// A reverse proxy or CDN in front of the server, such as CloudFront, adds a
/// secret header to every request it forwards. With the gate on, the server
/// refuses every HTTP request, the WebSocket upgrade included, with 403 unless
/// that header carries the current or the previous secret. Two secrets let a
/// rotation proceed without refusals: add the new secret as `secret` and keep
/// the old one as `previous_secret` until the proxy sends only the new one.
#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct OriginGateConfig {
    /// Refuse requests without a matching header. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// The header name, matched case-insensitively.
    #[serde(default = "default_origin_gate_header")]
    pub header: String,
    /// The current secret. Required when the gate is on.
    #[serde(default)]
    pub secret: Option<String>,
    /// The previous secret, accepted during a rotation.
    #[serde(default)]
    pub previous_secret: Option<String>,
    /// Admit requests from a loopback peer without the header, as a health
    /// server that listens only on loopback does. Off by default: a proxy on
    /// the same host also connects from loopback, so its requests would skip
    /// the gate.
    #[serde(default)]
    pub exempt_loopback: bool,
    /// When not empty, a request that passed the header check may reach only
    /// these exact paths; any other path gets 404. Empty, the default, allows
    /// every path. An exempt loopback peer reaches every path.
    #[serde(default)]
    pub allowed_paths: Vec<String>,
    /// Where to read the client address of a request that passed the header
    /// check (#1993). Unset, the default, keeps the TCP peer address, which
    /// behind a proxy or CDN is the proxy's. The header is trusted only on
    /// requests that carried the gate secret, so a direct client cannot
    /// choose its own address.
    #[serde(default)]
    pub client_ip_source: Option<ClientIpSource>,
}

/// The request header that carries the client address behind a trusted
/// proxy (#1993).
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ClientIpSource {
    /// CloudFront's `CloudFront-Viewer-Address`: the viewer's IP and source
    /// port, such as `198.51.100.10:46532` or `2001:db8::1:46532`. The origin
    /// request policy must forward it.
    CloudfrontViewerAddress,
    /// The last `X-Forwarded-For` entry: the address that the proxy in front
    /// of the server saw. Earlier entries come from the client and are not
    /// trusted.
    XForwardedFor,
}

impl Default for OriginGateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            header: default_origin_gate_header(),
            secret: None,
            previous_secret: None,
            exempt_loopback: false,
            allowed_paths: Vec::new(),
            client_ip_source: None,
        }
    }
}

// Debug shows whether each secret is set and never its value.
impl std::fmt::Debug for OriginGateConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |secret: &Option<String>| secret.as_ref().map(|_| super::REDACTED_SECRET);
        f.debug_struct("OriginGateConfig")
            .field("enabled", &self.enabled)
            .field("header", &self.header)
            .field("secret", &redact(&self.secret))
            .field("previous_secret", &redact(&self.previous_secret))
            .field("exempt_loopback", &self.exempt_loopback)
            .field("allowed_paths", &self.allowed_paths)
            .field("client_ip_source", &self.client_ip_source)
            .finish()
    }
}

/// Per-encoding game-data payload ceilings (issue #634).
///
/// Every field is optional; an encoding left as `None` (and the whole block
/// being absent) keeps the `security.max_message_size` frame cap for that
/// encoding. The block itself is strict-admission, so a typo'd encoding name
/// fails startup instead of silently capping nothing. A cap on an encoding
/// whose `protocol.enable_*_game_data` knob is off is inert: negotiation
/// refuses the encoding regardless, and the disclosure omits it.
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GameDataBytesLimits {
    /// Text-lane JSON payloads, measured as canonical JSON bytes (the same
    /// measure the relay byte budgets charge).
    #[serde(default)]
    pub json: Option<usize>,
    /// MessagePack binary payloads, measured as raw bytes.
    #[serde(default)]
    pub message_pack: Option<usize>,
    /// rkyv binary payloads, measured as raw bytes.
    #[serde(default)]
    pub rkyv: Option<usize>,
    /// Protocol Buffers binary payloads, measured as raw bytes.
    #[serde(default)]
    pub protobuf: Option<usize>,
}

/// The effective game-data payload cap for one encoding, resolved once for
/// every ingress route and disclosure.
///
/// `configured` distinguishes a deployment's explicit per-encoding cap from
/// the `max_message_size` fallback so rejection text can keep its exact
/// legacy shape when no per-encoding knob is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EffectiveGameDataCap {
    /// Maximum admitted payload bytes in the encoding's own measure.
    pub(crate) max_bytes: usize,
    /// Whether an explicit `max_game_data_bytes` cap supplied `max_bytes`.
    pub(crate) configured: bool,
}

impl GameDataBytesLimits {
    /// The configured cap for `encoding`, in the encoding's own measure
    /// (canonical JSON bytes on the text lane, raw bytes on the binary lane).
    #[must_use]
    pub const fn cap_for(&self, encoding: GameDataEncoding) -> Option<usize> {
        match encoding {
            GameDataEncoding::Json => self.json,
            GameDataEncoding::MessagePack => self.message_pack,
            GameDataEncoding::Rkyv => self.rkyv,
            GameDataEncoding::Protobuf => self.protobuf,
        }
    }

    /// Resolve the effective game-data payload cap for `encoding`: the
    /// configured per-encoding cap, else `max_message_size`, clamped to
    /// `max_message_size`.
    ///
    /// Every ingress route and `ProtocolInfo` disclosure uses this helper so
    /// a configured cap, the fallback, and the clamp cannot drift apart.
    #[must_use]
    pub(crate) fn effective_cap(
        limits: Option<&Self>,
        encoding: GameDataEncoding,
        max_message_size: usize,
    ) -> EffectiveGameDataCap {
        match limits.and_then(|limits| limits.cap_for(encoding)) {
            Some(cap) => EffectiveGameDataCap {
                max_bytes: cap.min(max_message_size),
                configured: true,
            },
            None => EffectiveGameDataCap {
                max_bytes: max_message_size,
                configured: false,
            },
        }
    }

    /// Iterate the configured caps in the canonical `ProtocolInfo`
    /// advertisement order (encoding declaration order).
    pub fn configured_in_canonical_order(
        &self,
    ) -> impl Iterator<Item = (GameDataEncoding, usize)> + '_ {
        [
            GameDataEncoding::Json,
            GameDataEncoding::MessagePack,
            GameDataEncoding::Rkyv,
            GameDataEncoding::Protobuf,
        ]
        .into_iter()
        .filter_map(|encoding| Some((encoding, self.cap_for(encoding)?)))
    }

    /// Whether at least one encoding cap is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.json.is_none()
            && self.message_pack.is_none()
            && self.rkyv.is_none()
            && self.protobuf.is_none()
    }
}

/// Verification-key configuration for optional tenant `connect_token`s
/// (issue #517).
///
/// Configure exactly one source: the inline `public_key`, or a
/// `public_key_path` file whose trimmed contents are the same base64 key
/// (the loader folds the file into `public_key` at load time, so runtime
/// code only ever reads the inline value). The key is the control plane's
/// Ed25519 *public* key — 32 bytes, standard or URL-safe base64.
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConnectTokenConfig {
    /// Base64-encoded 32-byte Ed25519 public verification key.
    #[serde(default)]
    pub public_key: String,
    /// Path to a file whose trimmed contents are the same base64 key.
    /// Consulted only when `public_key` is empty; configuring both is a
    /// startup error (dead configuration).
    #[serde(default)]
    pub public_key_path: Option<String>,
    /// Require a verified `connect_token` for every application that does
    /// not opt out (issue #574). When `true`, an `Authenticate` without a
    /// `connect_token` is refused with `CONNECT_TOKEN_REQUIRED` instead of
    /// falling back to public-`app_id` semantics; a per-app
    /// `require_connect_token` flag on an [`AppRegistrationEntry`]
    /// overrides this default per tenant (`Some(false)` opts that app out
    /// of an enforced deployment, `Some(true)` enforces a single app).
    /// Open-policy mode has no registry, so only this global default
    /// reaches it; arming it there also closes the legacy
    /// skip-`Authenticate` path (the handshake must complete within the
    /// auth deadline). Enforcement posture reloads on `SIGHUP` together
    /// with the verification key.
    #[serde(default)]
    pub required: bool,
}

/// Transport-level security configuration.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct TransportSecurityConfig {
    #[serde(default)]
    pub tls: TlsServerConfig,
    #[serde(default)]
    pub token_binding: TokenBindingConfig,
}

/// TLS server configuration.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct TlsServerConfig {
    /// Enable HTTPS/TLS termination for the HTTP + WebSocket listener.
    #[serde(default)]
    pub enabled: bool,
    /// Path to the PEM-encoded certificate chain presented to clients.
    #[serde(default)]
    pub certificate_path: Option<String>,
    /// Path to the PEM-encoded private key corresponding to the certificate chain.
    #[serde(default)]
    pub private_key_path: Option<String>,
    /// Optional path to a PEM bundle of trusted client roots when client auth is enabled.
    #[serde(default)]
    pub client_ca_cert_path: Option<String>,
    /// Whether client certificates are required.
    #[serde(default = "default_client_auth_mode")]
    pub client_auth: ClientAuthMode,
    /// The rustls crypto provider (#2041). `aws-lc-rs` needs a binary built
    /// with the `tls-aws-lc-rs` Cargo feature.
    #[serde(default)]
    pub crypto_provider: TlsCryptoProvider,
    /// Hold no TLS buffer while a connection waits (#2019): the listener
    /// drives rustls's unbuffered API and frees each buffer when it drains.
    /// `false` uses tokio-rustls's buffered stream, which keeps a 4 KiB read
    /// buffer for each connection's whole life.
    #[serde(default = "default_tls_lean_buffers")]
    pub lean_buffers: bool,
}

impl Default for TlsServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            certificate_path: None,
            private_key_path: None,
            client_ca_cert_path: None,
            client_auth: default_client_auth_mode(),
            crypto_provider: TlsCryptoProvider::default(),
            lean_buffers: default_tls_lean_buffers(),
        }
    }
}

/// The rustls crypto provider for built-in TLS (#2041).
///
/// Both providers offer the same cipher suites and key exchange groups, in
/// the same order, so a client negotiates the same parameters with either.
#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsCryptoProvider {
    /// ring, in every build with the `tls` feature.
    #[default]
    #[serde(rename = "ring")]
    Ring,
    /// aws-lc-rs, an experiment. It needs the `tls-aws-lc-rs` Cargo feature.
    #[serde(rename = "aws-lc-rs")]
    AwsLcRs,
}

impl TlsCryptoProvider {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Ring => "ring",
            Self::AwsLcRs => "aws-lc-rs",
        }
    }
}

impl<'de> Deserialize<'de> for TlsCryptoProvider {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let token = raw.trim();

        if token.eq_ignore_ascii_case("ring") {
            Ok(Self::Ring)
        } else if token.eq_ignore_ascii_case("aws-lc-rs") {
            Ok(Self::AwsLcRs)
        } else {
            Err(serde::de::Error::custom(format!(
                "invalid TLS crypto provider '{raw}', expected one of: ring, aws-lc-rs"
            )))
        }
    }
}

impl fmt::Display for TlsCryptoProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Optional token binding / zero-trust enforcement for WebSocket clients.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct TokenBindingConfig {
    /// Enables support for token binding subprotocol negotiation.
    #[serde(default)]
    pub enabled: bool,
    /// Require clients to request/comply with the token binding subprotocol.
    /// Requires [`Self::enabled`] to be true.
    #[serde(default)]
    pub required: bool,
    /// Bind every proof to the authenticated mTLS leaf-certificate SHA-256 fingerprint.
    /// Requires mandatory token binding, built-in TLS, and optional or required TLS client auth.
    #[serde(default)]
    pub require_client_fingerprint: bool,
    /// Name of the WebSocket subprotocol clients must advertise.
    /// When enabled, this must be one nonempty ASCII HTTP token. Spaces,
    /// commas, other separators, controls, and non-ASCII characters are invalid.
    #[serde(default = "default_token_binding_subprotocol")]
    pub subprotocol: String,
    /// Signing scheme used for per-frame proofs.
    #[serde(default)]
    pub scheme: TokenBindingScheme,
}

impl Default for TokenBindingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            required: false,
            require_client_fingerprint: false,
            subprotocol: default_token_binding_subprotocol(),
            scheme: TokenBindingScheme::ServerNonceHkdfSha256,
        }
    }
}

/// Client authentication mode for TLS.
#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuthMode {
    #[default]
    None,
    Optional,
    Require,
}

impl ClientAuthMode {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Optional => "optional",
            Self::Require => "require",
        }
    }
}

impl<'de> Deserialize<'de> for ClientAuthMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let token = raw.trim();

        if token.eq_ignore_ascii_case("none") {
            Ok(Self::None)
        } else if token.eq_ignore_ascii_case("optional") {
            Ok(Self::Optional)
        } else if token.eq_ignore_ascii_case("require") {
            Ok(Self::Require)
        } else {
            Err(serde::de::Error::custom(format!(
                "invalid client auth mode '{raw}', expected one of: none, optional, require"
            )))
        }
    }
}

impl fmt::Display for ClientAuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single application registration loaded from configuration.
///
/// Each entry defines the public identifier and limits for one application
/// allowed to connect when `enforce_app_id_allowlist` is enabled. It contains
/// no client credential and does not establish hostile-client identity.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct AppRegistrationEntry {
    /// Unique identifier clients send in the `Authenticate` message.
    pub app_id: String,
    /// Human-readable name returned to the client after app identification.
    pub app_name: String,
    /// Optional maximum number of rooms this application may create. Must be
    /// `> 0` when set: a zero cap rejects every creation for this app
    /// (startup validation rejects it).
    #[serde(default)]
    pub max_rooms: Option<u32>,
    /// Optional maximum number of players per room for this application. Must
    /// be `> 0` when set: a zero cap rejects every join for this app (startup
    /// validation rejects it).
    #[serde(default)]
    pub max_players_per_room: Option<u8>,
    /// Optional per-minute request rate limit for this application. Must be
    /// `> 0` when set: a zero budget rejects every `Authenticate` for this
    /// app (startup validation rejects it).
    ///
    /// Enforced as two sliding windows: the application-wide ceiling, plus a
    /// per-source (IP) share of half the ceiling (at least one) so a single
    /// source cannot continuously exhaust the app's budget and lock out
    /// legitimate handshakes (issue #502).
    #[serde(default)]
    pub rate_limit_per_minute: Option<u32>,
    /// Optional per-sender game-data relay byte budget override for this
    /// application (issue #530): admitted relay payload charges draw from
    /// this budget instead of the server-wide `rate_limit.max_relay_bytes`
    /// default, so hosted tiers can bound tenants independently (e.g. a
    /// paid tier above the default, or a trial tier below it). Must be
    /// `> 0` when set: a zero override rejects every relayed game-data
    /// frame for this app (startup validation rejects it).
    #[serde(default)]
    pub max_relay_bytes: Option<u64>,
    /// Optional per-app tenant-credential enforcement override (issue
    /// #574): `Some(true)` refuses this app's token-less `Authenticate`
    /// handshakes with `CONNECT_TOKEN_REQUIRED`, `Some(false)` exempts this
    /// app from a server-global `security.connect_token.required`, and
    /// `None` inherits the global default. Startup validation rejects
    /// `Some(true)` while no verification key is configured: enforcement
    /// would refuse every handshake for the app with no remedy.
    #[serde(default)]
    pub require_connect_token: Option<bool>,
}

/// The external app-registry file contract (issue #516): the same
/// [`AppRegistrationEntry`] shape as `security.allowed_apps`, under a
/// required top-level `apps` key. Strict admission (`deny_unknown_fields` on
/// the wrapper and on every entry) so a typo'd cap or a stray `app_secret`
/// fails loudly instead of being ignored: the registry file must never carry
/// credential material, and a silently-dropped entry would shrink the
/// registry invisibly. There are no legacy aliases here — the file is a new
/// contract, not a second copy of the main config syntax.
///
/// Lives beside the other security structs so the module's structural
/// `deny_unknown_fields` scan covers it too.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppAuthFile {
    pub apps: Vec<AppRegistrationEntry>,
}

#[cfg(test)]
mod tests {
    use super::{SecurityConfig, TlsCryptoProvider};
    use syn::visit::Visit;
    use syn::ItemStruct;

    #[test]
    fn tls_crypto_provider_tokens_round_trip() {
        for (provider, token) in [
            (TlsCryptoProvider::Ring, "ring"),
            (TlsCryptoProvider::AwsLcRs, "aws-lc-rs"),
        ] {
            assert_eq!(provider.as_str(), token);
            assert_eq!(provider.to_string(), token);
            assert_eq!(
                serde_json::to_value(provider).expect("serialize the provider"),
                serde_json::Value::String(token.to_string())
            );
            let padded = format!(" {} ", token.to_uppercase());
            let parsed: TlsCryptoProvider =
                serde_json::from_value(serde_json::Value::String(padded))
                    .expect("tokens are trimmed and case-insensitive");
            assert_eq!(parsed, provider);
        }
        assert_eq!(TlsCryptoProvider::default(), TlsCryptoProvider::Ring);
        let error = serde_json::from_value::<TlsCryptoProvider>(serde_json::Value::String(
            "openssl".to_string(),
        ))
        .expect_err("an unknown provider is refused");
        assert!(error
            .to_string()
            .contains("expected one of: ring, aws-lc-rs"));
    }

    /// Structural pin for #510: every config struct in this file carries
    /// `#[serde(deny_unknown_fields)]`. The security subtree is
    /// strict-admission — an unknown key here is a typo'd security knob and
    /// must fail startup loudly instead of silently substituting that knob's
    /// default (a `tls.enable` typo must not start the server plaintext).
    /// A security struct added without the attribute fails this scan. The
    /// walk descends into nested non-test modules, so a struct cannot escape
    /// the pin by hiding inside one.
    #[test]
    fn every_security_config_struct_denies_unknown_fields() {
        struct StructCollector {
            structs: Vec<ItemStruct>,
        }
        impl<'ast> Visit<'ast> for StructCollector {
            fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
                if item.ident == "tests" {
                    return; // test-helper structs must not join the contract
                }
                syn::visit::visit_item_mod(self, item);
            }

            fn visit_item_struct(&mut self, item: &'ast ItemStruct) {
                self.structs.push(item.clone());
                syn::visit::visit_item_struct(self, item);
            }
        }

        let source = include_str!("security.rs");
        let parsed = syn::parse_file(source).expect("security.rs parses as Rust");
        let mut collector = StructCollector {
            structs: Vec::new(),
        };
        collector.visit_file(&parsed);

        assert!(
            collector.structs.len() >= 5,
            "the scan must see the security structs (found {}); \
             if the module was restructured, update this pin deliberately",
            collector.structs.len()
        );
        let structs_without_deny: Vec<String> = collector
            .structs
            .iter()
            .filter(|item_struct| {
                !item_struct.attrs.iter().any(|attr| {
                    let syn::Meta::List(list) = &attr.meta else {
                        return false;
                    };
                    attr.path().is_ident("serde")
                        && list.tokens.to_string().contains("deny_unknown_fields")
                })
            })
            .map(|item_struct| item_struct.ident.to_string())
            .collect();
        assert!(
            structs_without_deny.is_empty(),
            "every security config struct must carry #[serde(deny_unknown_fields)] \
             (issue #510): missing on {structs_without_deny:?}"
        );
    }

    /// `deny_unknown_fields` coexists with the deprecated serde aliases:
    /// a raw deserialization (bypassing the loader's legacy normalization,
    /// which renames them pre-parse) accepts the alias names alone, while an
    /// unknown key in the same document is still rejected. The
    /// loader-intake path is pinned separately in `loader.rs`.
    #[test]
    fn serde_aliases_still_deserialize_under_strict_admission() {
        let config: SecurityConfig = serde_json::from_str(
            r#"{
                "require_websocket_auth": true,
                "authorized_apps": [{"app_id": "game", "app_name": "Game"}]
            }"#,
        )
        .expect("deprecated aliases are known names under deny_unknown_fields");
        assert!(config.enforce_app_id_allowlist);
        assert_eq!(config.allowed_apps[0].app_id, "game");

        let err = serde_json::from_str::<SecurityConfig>(
            r#"{
                "require_websocket_auth": true,
                "requrie_metrics_auth": true
            }"#,
        )
        .expect_err("an unknown key beside the aliases is still rejected");
        assert!(
            err.to_string().contains("unknown field"),
            "error must name the unknown key: {err}"
        );
    }
}
